//! Every required target with explicit platform verdicts, and exact-head
//! evidence. The test peers supply scope, recipes and the current EVT position.
use super::{GateUnit, LandAsk, Proved, Remotes, Staged};
use crate::{
    attempt::{Bound, Evidence, Mode, digest},
    builds::{Change, DispatchPass, Want},
    contract_read,
    evidence::{
        Checked, Passed, Review, Target, VisitCutoff, Writers, complete_originals, main_carries,
        mended, merged, reviews,
    },
    flow::Flow,
    follow,
    git::full_head,
    history,
    landing::Stage,
    past::{Base, Past},
    plan,
    required::Source,
    review_facts::MainFact,
    review_judge::{Judgement, Limits, Outcome, judge_early, judge_with},
    review_policy::PolicyDoc,
    risk,
    standing::{Broken, Minimum, Standing, Status, ends, fails, on},
};
use anyhow::{Context, Result, ensure};
use futures::future::BoxFuture;
use hgl_ai_kit::{
    Hub, Message,
    hub::{Held, HeldDocs, Revision, StreamState},
};
use serde_json::Value;
use std::{
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

/// Read-only inputs for admission. A push always goes through Gate::check
/// with its own fresh proof and owner collection.
#[derive(Default)]
pub(crate) struct Survey {
    pub selected: crate::history::Selection,
    pub refs: BTreeMap<String, String>,
    pub risks: BTreeMap<u64, Option<hgl_ai_kit::hub::Doc>>,
    pub answers: BTreeMap<u64, Result<crate::attempt::Answer, String>>,
    owners: Owners,
    policy: tokio::sync::OnceCell<Result<PolicyDoc, String>>,
}

/// By target and platform.
pub type Works = BTreeMap<(String, String), Work>;

pub struct Work {
    pub build: u64,
    pub verdict: u64,
    pub build_recipe: u64,
    pub test_recipe: u64,
    pub packed: BTreeMap<String, String>,
    /// Of a gate on an earlier main. `None`: on the staged one.
    pub base: Option<Base>,
}

/// What the forge's receiver said of the pull request, asked before the
/// evidence was read. A change after that refuses the attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asked {
    pub receiver: String,
    pub visit: String,
    pub facts: String,
    /// The issues that the question named.
    pub issues: Vec<u64>,
    /// Evidence for this visit is stored after this EVT place.
    pub after: u64,
    /// The first EVT place proved to be of this visit, or 0 if the lander saw
    /// no other visit before.
    pub began: u64,
    /// The receiver's move time and the EVT floor inherited from old receivers.
    pub moved: Option<(hgl_ai_kit::Time, u64)>,
    /// Receiver heads and their exclusive EVT bounds, ending at this visit.
    pub trail: Vec<(String, u64)>,
}

impl Asked {
    pub(crate) fn cutoff(asked: Option<&Self>, push: u64) -> VisitCutoff {
        VisitCutoff::for_visit(
            push,
            asked.map_or(0, |a| a.after),
            asked.is_some_and(|a| a.began == 0),
            asked.and_then(|a| a.moved),
        )
    }
}

/// A bound place as the hub gave it, before what it holds was read.
pub(super) struct Before {
    at: StreamState,
    /// Of a single document. A set and an event have none.
    revision: Option<Revision>,
    event: bool,
}

pub struct Gate<'a, M = Arc<Message>> {
    pub write_v5: bool,
    /// Whether a landing without flow rules may use a scoped mark.
    pub write_scoped: bool,
    /// Where a repository train of one may use `landing-attempt.v9` as well.
    pub write_v9: &'a BTreeSet<String>,
    /// `Err`: why the forge cannot check a landing.
    pub asked: Result<&'a Asked, &'a str>,
    pub events: &'a [M],
    /// Every other EVT place through the last one read.
    pub passed: &'a Passed,
    pub settings: &'a Path,
    pub scope: &'a [&'a str],
    /// The full name of the repository on the forge.
    pub full_repo: &'a str,
    /// The issues, beside the task, whose events are among these.
    pub issues: &'a risk::Issues,
    /// How long the forge has to read the risk again.
    pub risk_wait: chrono::Duration,
    /// The labels that keep a pull request from landing, as they are in force
    /// at each call.
    pub hold_labels: &'a (dyn Fn() -> Vec<String> + Sync),
    /// Those that only keep a gate from starting.
    pub wait_labels: &'a [String],
    /// Whether its gate has begun, or that of its group is saved.
    pub started: bool,
    /// The review judge's figures.
    pub limits: Limits,
    /// The target that changed. What else is to be proved is worked out again
    /// at each check (`required::Source`).
    pub unit: &'a str,
    /// The owner's rows that chose the unit, if they did (`plan::unit_of`).
    pub rows: Option<&'a Value>,
    /// The installed `hgl-ai-checks`.
    pub checks: Option<&'a Path>,
    pub work: &'a Works,
    pub revoked: &'a (dyn Fn(&str, u64) -> bool + Sync),
    /// Whether an event about the change was delivered after these.
    pub news: &'a (dyn Fn() -> bool + Sync),
    /// Called once both checks of an attempt hold, before the push.
    pub held: &'a (dyn Fn() -> BoxFuture<'a, Result<()>> + Sync),
}

#[derive(PartialEq, Eq)]
pub(super) struct Decision {
    pub review: Judgement,
    above_predecessor: bool,
    /// The changed target first.
    targets: Vec<GateUnit>,
    /// True when the changed target is a shared library (`libs/<name>/`), not deployed.
    pub(super) library: bool,
    /// Of each target on each of its platforms, in that order.
    passes: Vec<DispatchPass>,
    /// The earlier main of each, if it was not on the staged one.
    bases: Vec<Option<Base>>,
    pub read: Option<contract_read::Read>,
    /// Whether it rests on the architect's sign-off.
    bar: bool,
    settings: String,
    questions: Option<Arc<Questions>>,
    pub(super) flow: Flow,
    /// [PolicyDoc::full_train] of the rules that it was judged by.
    pub(super) full_train: bool,
    pub(super) snapshot: Option<u64>,
    pub(super) signoff: Option<u64>,
    risk: risk::At,
    pub(super) holds: Vec<String>,
    limits: Limits,
}

fn judged(policy: Result<&PolicyDoc, &str>, facts: &Checked<'_>, limits: &Limits) -> Judgement {
    let (change, receipts) = (&facts.change, &facts.receipts);
    judge_early(policy, change, receipts, limits, &facts.early)
}

/// The review that the landing asks for. `waived`: the tier at which the landing
/// settings ask for none. Rules that cannot be read show no freeze either, so a
/// waiver does not pass them.
fn required(
    policy: Result<&PolicyDoc, &str>,
    facts: &Checked<'_>,
    judged: Judgement,
    waived: Option<u8>,
    limits: &Limits,
) -> Result<Judgement> {
    match waived {
        Some(tier) if !matches!(judged.outcome, Outcome::Unreadable(_)) => Ok(judged.waived(tier)),
        _ => facts.require_review(policy, judged, limits),
    }
}

async fn assess(
    hub: &dyn Hub,
    facts: &Checked<'_>,
    waived: Option<u8>,
    limits: &Limits,
    above_predecessor: bool,
    write_v5: bool,
) -> Result<(Judgement, PolicyDoc)> {
    let mut policy = PolicyDoc::read(hub, limits).await;
    if above_predecessor {
        policy = policy.map(PolicyDoc::above_predecessor);
    }
    let rules = policy.map_err(anyhow::Error::msg)?;
    rules.rows().map_err(|e| anyhow::anyhow!("{e}"))?;
    let now = hub.clock().now();
    let flow = Flow::for_push(
        &rules.flow,
        facts.target,
        &facts.change,
        limits,
        now,
        write_v5,
    );
    let mut review = judged(Ok(&rules), facts, limits);
    if flow.land(2) {
        review = required(Ok(&rules), facts, review, waived, limits)?;
    } else {
        review.outcome = Outcome::Skipped;
    }
    if flow.land(7) {
        require_unfrozen(&rules, facts.target.repo, now)?;
    }
    review.judged = flow.judged;
    Ok((review, rules))
}

pub(super) async fn same_revision(hub: &dyn Hub, revision: Option<u64>) -> Result<()> {
    ensure!(
        PolicyDoc::current_revision(hub).await? == revision,
        "rules changed during gate"
    );
    Ok(())
}

fn require_unfrozen(rules: &PolicyDoc, repo: &str, now: hgl_ai_kit::Time) -> Result<()> {
    ensure!(
        !rules.frozen(repo, now),
        "repository frozen at rules r{}",
        rules.revision()
    );
    Ok(())
}

/// v2's `holds_status`, by the labels of the document that gives the tier. Its
/// revision is read again last before the push, so a label put on until then
/// stops it.
pub(crate) fn require_unheld(pr: &[String], holds: &[String]) -> Result<()> {
    ensure!(
        !holds.is_empty() && holds.iter().all(|label| !label.trim().is_empty()),
        "no-hold requires nonempty hold_labels"
    );
    match matching(pr, holds) {
        Some(held) => Err(fails(7, format!("held by the pull request's label {held}"))),
        None => Ok(()),
    }
}

/// A label that only delays a start. It says nothing of work that began or is tested.
pub(crate) fn require_no_wait(pr: &[String], waits: &[String]) -> Result<()> {
    match matching(pr, waits) {
        Some(label) => Err(fails(7, format!("no new gate under the label {label}"))),
        None => Ok(()),
    }
}

/// The labels of the pull request that are on this list, in whatever case.
fn matching(pr: &[String], list: &[String]) -> Option<String> {
    let on = pr.iter().filter(|label| {
        let label = label.trim();
        list.iter().any(|l| l.trim().eq_ignore_ascii_case(label))
    });
    let on: Vec<_> = on.map(String::as_str).collect();
    (!on.is_empty()).then(|| on.join(", "))
}

impl Decision {
    pub(super) fn changed(&self) -> Result<&GateUnit> {
        self.targets.first().context("no gate target")
    }

    /// The exact evidence, for the record of the attempt.
    pub(super) fn proofs(&self) -> Vec<Proved> {
        let targets = self.targets.iter();
        let each = targets.flat_map(|t| t.platforms.iter().map(move |p| (&t.unit, p)));
        each.zip(self.passes.iter().zip(&self.bases))
            .map(|((unit, platform), (pass, base))| {
                let main = base.as_ref().map(|base| base.main.clone());
                Proved::of(unit, platform, pass, main)
            })
            .collect()
    }

    /// Each place that the decision rests on. Ask before reading them for
    /// the check whose result is pushed: a stream made again after this has
    /// another time, and the receiver refuses.
    pub(super) async fn before(&self, hub: &dyn Hub) -> Result<Vec<Before>> {
        let mut before = Vec::new();
        for kind in history::kinds(self.read.is_some(), self.bar) {
            if self.flow.mark.is_some()
                && self.passes.is_empty()
                && (kind.starts_with("evt.builder.") || kind.starts_with("evt.tester."))
            {
                continue;
            }
            before.push(Before {
                at: hub.stream_state(kind).await?,
                revision: None,
                event: true,
            });
        }
        let rules = self.review.revision.context("no rules revision")?;
        let mut documents = BTreeMap::from([(PolicyDoc::RULES, Revision(rules))]);
        for pass in &self.passes {
            documents.extend(pass.records.iter().map(|(key, r)| (key.as_str(), *r)));
        }
        documents.insert(&self.risk.key, self.risk.revision);
        for (key, revision) in documents {
            before.push(Before {
                at: hub.stream_state(key).await?,
                revision: Some(revision),
                event: false,
            });
        }
        if self.flow.mark.is_none() || self.flow.land(7) {
            before.push(Before {
                at: hub.stream_state(&format!("{PREFIX}>")).await?,
                revision: None,
                event: false,
            });
        }
        Ok(before)
    }

    /// The evidence of the attempt. `read`: how far EVT was read.
    pub(super) fn evidence(&self, asked: &Asked, before: Vec<Before>, read: u64) -> Evidence {
        let hub = before.into_iter().map(|b| Bound {
            after: match b.revision {
                Some(revision) => revision.0,
                None if b.event => read,
                None => b.at.last,
            },
            stream: b.at.stream,
            subject: b.at.subject,
            created: b.at.created,
        });
        Evidence {
            issues: asked.issues.clone(),
            facts: asked.facts.clone(),
            hub: hub.collect(),
            settings: digest(self.settings.as_bytes()),
        }
    }

    async fn verify_work(&self, hub: &dyn Hub) -> Result<()> {
        for pass in &self.passes {
            for (key, revision) in &pass.records {
                ensure!(
                    hub.doc_get(key)
                        .await?
                        .is_some_and(|d| d.revision == *revision),
                    "work changed during gate"
                );
            }
        }
        Ok(())
    }

    async fn verify_rules(&self, hub: &dyn Hub, facts: &Checked<'_>) -> Result<PolicyDoc> {
        let waived = match self.review.outcome {
            Outcome::Waived { tier } => Some(tier),
            _ => None,
        };
        let (current, rules) = assess(
            hub,
            facts,
            waived,
            &self.limits,
            self.above_predecessor,
            self.flow.mark.is_some(),
        )
        .await?;
        ensure!(
            current == self.review,
            "rules changed during gate ({})",
            current.shown(&self.limits)
        );
        Ok(rules)
    }

    // A replacement takes effect on the document write, even if its
    // publisher stops before emitting an event. Revisit every dependency
    // of each pass, including the producers behind restatements.
    pub(super) async fn before_acceptance(
        &self,
        hub: &dyn Hub,
        facts: &Checked<'_>,
        settings: &Path,
        owners: &Owners,
    ) -> Result<PolicyDoc> {
        if let Some(q) = &self.questions {
            q.verify(&owners.docs(hub).await?)?;
        }
        let rules = self.verify_rules(hub, facts).await?;
        self.verify_work(hub).await?;
        self.risk.verify(hub).await?;
        self.verify_settings(settings)?;
        Ok(rules)
    }

    /// The second collect, after the lease refresh and the EVT tail read.
    /// Each revision is per document and only rises, so if this pass reads
    /// every revision [Self::before_acceptance] compared, all of them held
    /// at the tail read. A write during any earlier read is seen here. The
    /// receiver refuses the push for a later one, by the places that the
    /// attempt binds (#2962).
    pub(super) async fn unchanged(&self, hub: &dyn Hub, owners: &Owners) -> Result<()> {
        if let Some(q) = &self.questions {
            q.verify(&owners.docs(hub).await?)?;
        }
        same_revision(hub, self.review.revision).await?;
        self.verify_work(hub).await?;
        // The last hub read before the push (req.forge.refresh-risk.v1, step 6).
        self.risk.verify(hub).await
    }

    /// No await between these local checks and submission.
    pub(super) fn settled(
        &self,
        settings: &Path,
        rules: &PolicyDoc,
        repo: &str,
        now: hgl_ai_kit::Time,
        holds: &[String],
    ) -> Result<()> {
        ensure!(self.flow.live(now), "waiver expired during gate");
        if self.flow.land(7) {
            require_unfrozen(rules, repo, now)?;
        }
        if self.flow.mark.is_none() || self.flow.land(7) {
            ensure!(self.holds == holds, "hold labels changed during gate");
        }
        self.verify_settings(settings)
    }

    fn verify_settings(&self, settings: &Path) -> Result<()> {
        ensure!(
            self.settings == std::fs::read_to_string(settings)?,
            "landing settings changed"
        );
        Ok(())
    }
}

/// The identities the owner revoked (`landing.revoked`), read with the rest
/// of the protected settings. A value that is not a place refuses the file.
fn revocations(file: &Value) -> Result<impl Fn(&str, u64) -> bool> {
    let mut rows = Vec::new();
    for row in file["landing"]["revoked"].as_array().into_iter().flatten() {
        let through = match row.get("through_seq") {
            None => u64::MAX,
            Some(n) => n.as_u64().context("invalid revocation place")?,
        };
        let identity = row["identity"].as_str().context("invalid revocation")?;
        rows.push((identity.to_owned(), through));
    }
    Ok(move |sender: &str, seq| rows.iter().any(|(id, to)| id == sender && seq <= *to))
}

impl<M: Borrow<Message>> Gate<'_, M> {
    /// Whether a train of so many members writes the scoped mark of this gate. A
    /// repository train of one has a switch of its own, as v9 came after the others.
    /// `full`: whether the bound rules leave it the full gate, which v9 states.
    pub(super) fn takes_train(&self, repo: &str, mode: Mode, members: usize, full: bool) -> bool {
        let one = mode == Mode::Repository && members == 1;
        self.write_scoped && (!one || full && self.write_v9.contains(repo))
    }

    /// Have the forge read the risk again for this one dispatch, no longer
    /// than the lease lasts. Every retry asks again. See [super::Proving].
    pub(super) async fn prove(
        &self,
        hub: &dyn Hub,
        ask: &LandAsk,
        lease: hgl_ai_kit::Time,
        train: bool,
    ) -> Result<risk::Proof> {
        let target = Target {
            repo: &ask.repo,
            pr: ask.pr,
            issue: ask.task(),
            head: &ask.head,
            main: "",
        };
        let originals = complete_originals(self.events, self.passed).map_err(anyhow::Error::msg)?;
        // Preserve the early refusal when no rule can change this check.
        // Otherwise weigh needs the refreshed labels to select the row.
        if let Err(e) = require_clear_threads(target, &originals) {
            let doc = hub.doc_get(PolicyDoc::RULES).await?;
            if doc.is_none_or(|d| d.value.get("flow").is_none() && d.value.get("waivers").is_none())
            {
                return Err(e);
            }
        }
        let (seen, _) = crate::tier::bound(target, &originals)?;
        if train {
            let read = risk::Read {
                events: self.events,
                issues: self.issues,
                seen: &seen,
            };
            return risk::train_proof(hub, target, self.full_repo, &read, lease, self.risk_wait)
                .await;
        }
        let until = lease.min(hub.clock().now() + self.risk_wait);
        let proof = risk::ask(hub, target, seen.stay, until).await;
        proof.map_err(|e| on(1, format!("{e:#}")))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn check<'a>(
        &self,
        hub: &dyn Hub,
        remote: &Remotes,
        ask: &'a LandAsk,
        staged: &'a Staged,
        mark: &str,
        proof: &risk::Proof,
        train: Option<(&str, &super::TrainWork)>,
        owners: &Owners,
        current_evt: impl Future<Output = Result<u64>>,
    ) -> Result<(Decision, Checked<'a>)> {
        let (standing, decision) = self
            .weigh(
                hub,
                remote,
                ask,
                staged,
                Some(mark),
                train.map_or(Stage::Single, |(base, _)| Stage::Member {
                    base,
                    merge: &staged.merge,
                }),
                train.map(|(_, work)| work),
                Some(proof),
                None,
                owners,
                current_evt,
            )
            .await;
        match (standing.first, decision) {
            (None, Some(decision)) => Ok(decision),
            (Some(e), _) => Err(e),
            (None, None) => anyhow::bail!("landing not judged"),
        }
    }

    /// The land check: the judge of [Self::check], which dispatches nothing.
    /// Without a mark, the forge does not accept a landing yet.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn standing(
        &self,
        hub: &dyn Hub,
        remote: &Remotes,
        ask: &LandAsk,
        staged: &Staged,
        mark: Option<&str>,
        stage: Stage<'_>,
        survey: Option<&Survey>,
    ) -> Standing {
        let through = crate::tier::covered(self.events, self.passed);
        self.weigh(
            hub,
            remote,
            ask,
            staged,
            mark,
            stage,
            None,
            None,
            survey,
            survey.map_or(&Owners::default(), |s| &s.owners),
            std::future::ready(through.context("no EVT history")),
        )
        .await
        .0
    }

    /// Judge every prerequisite, each by itself where it can be, and give a
    /// decision only where all of them hold. Without a proof of the risk it
    /// is no ground to push.
    #[allow(clippy::too_many_arguments)]
    async fn weigh<'a>(
        &self,
        hub: &dyn Hub,
        remote: &Remotes,
        ask: &'a LandAsk,
        staged: &'a Staged,
        mark: Option<&str>,
        stage: Stage<'_>,
        train: Option<&super::TrainWork>,
        proof: Option<&risk::Proof>,
        survey: Option<&Survey>,
        owners: &Owners,
        current_evt: impl Future<Output = Result<u64>>,
    ) -> (Standing, Option<(Decision, Checked<'a>)>) {
        let mut st = Standing::default();
        if ask.pr != staged.pr || ask.head != staged.head {
            st.take::<()>(6, Err(anyhow::anyhow!("queue target changed")));
            return (st, None);
        }
        let target = Target {
            repo: &ask.repo,
            pr: ask.pr,
            issue: ask.task(),
            head: &ask.head,
            main: &staged.main,
        };
        let originals = complete_originals(self.events, self.passed).map_err(anyhow::Error::msg);
        let Some(originals) = st.take(1, originals) else {
            return (st, None);
        };

        let seen = st.take(1, crate::tier::bound(target, &originals));
        let settings = self.read_settings().and_then(|read| {
            // Its line can have been set since the round began.
            ensure!(!follow::is_followed(&read.1, target.repo), follow::REFUSED);
            Ok(read)
        });
        let settings = st.take(5, settings);
        let (Some((seen, draft)), Some((settings, file))) = (seen, settings) else {
            st.take::<()>(1, Err(anyhow::anyhow!("not judged without the settings")));
            return (st, None);
        };
        st.settings = (!settings.is_empty()).then(|| settings.clone());
        // Under other rows the paths can need another gate.
        if self
            .rows
            .is_some_and(|rows| rows != plan::rows(&file, target.repo))
        {
            st.take::<()>(1, Err(anyhow::anyhow!("landing settings changed")));
        }
        let cutoff = Asked::cutoff(self.asked.ok(), seen.after);
        let present = contract_read::Present::of(&seen, self.asked.ok());
        let read = risk::Read {
            events: self.events,
            issues: self.issues,
            seen: &seen,
        };
        let risk = match survey {
            Some(s) => risk::from_doc(
                s.risks[&ask.pr].as_ref(),
                target,
                self.full_repo,
                &read,
                None,
            ),
            None => risk::labels(hub, target, self.full_repo, &read, proof).await,
        };
        let risk = st.take(1, risk);
        st.unread = risk.is_none();
        st.risk_complete = risk.as_ref().is_some_and(|(at, _)| at.complete());
        st.risk_at = risk.as_ref().map(|(at, _)| at.revision);
        let holds = (self.hold_labels)();

        let names = risk.as_ref().map(|(_, labels)| &labels.issue.current[..]);
        let policy = match survey {
            Some(s) => s
                .policy
                .get_or_init(|| PolicyDoc::read(hub, &self.limits))
                .await
                .clone(),
            None => PolicyDoc::read(hub, &self.limits).await,
        };
        let above_predecessor = matches!(stage, Stage::Member { base, .. } if target.main != base);
        let policy = if above_predecessor {
            policy.map(PolicyDoc::above_predecessor)
        } else {
            policy
        };
        st.rules = policy
            .as_ref()
            .ok()
            .filter(|doc| doc.rows().is_ok())
            .map(PolicyDoc::revision)
            .filter(|&r| r > 0);
        let rules = policy.as_ref().map_err(String::as_str);
        // On line 1: the coordinator asks for the read itself, and would take
        // another line for a missing review or sign-off.
        let flow =
            self.write_v5 && rules.is_ok_and(|doc| crate::flow::applies(&doc.flow, target.repo));
        let needed = if self.unit == plan::CONTRACTS {
            Ok(Some(ReadPath::Contract))
        } else {
            read_needed(remote, target, staged, &file, stage, flow).await
        };
        let read = needed.and_then(|needed| {
            let Some(path) = needed else {
                return Ok(None);
            };
            let contract = matches!(path, ReadPath::Contract);
            // Read the designer from the current rules on every check.
            let designer = policy.as_ref().ok().and_then(PolicyDoc::designer);
            let listed = revocations(&file)?;
            let revoked = |who: &str, seq| (self.revoked)(who, seq) || listed(who, seq);
            contract_read::check(target, &originals, present, designer, contract, revoked).map(Some)
        });
        let facts = self
            .facts(
                remote,
                target,
                names,
                &originals,
                cutoff,
                &file,
                rules,
                stage,
                read.as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .map(|r| (r, present)),
            )
            .await;
        let facts = match facts {
            Ok(facts) => Some(facts),
            Err(e) => {
                let unread = (!e.is::<Broken>()).then(|| format!("the review is not judged: {e}"));
                let none = st.take(2, Err(e));
                if let Some(why) = unread {
                    st.take::<()>(1, Err(anyhow::Error::msg(why)));
                }
                none
            }
        };
        if let (Ok(doc), Some(facts), Some(_)) = (rules, &facts, names) {
            let flow = Flow::for_push(
                &doc.flow,
                target,
                &facts.change,
                &self.limits,
                hub.clock().now(),
                self.write_v5,
            );
            st.apply(flow);
        }
        let mut snapshot = None;
        if st.wait_for_draft(draft, || {
            require_clear_threads(target, &originals).map(|at| snapshot = Some(at))
        }) {
            return (st, None);
        }
        if let Some((at, labels)) = &risk {
            st.proof(1, at.closes_only_the_task());
            st.proof(7, require_unheld(&labels.pr.current, &holds));
        }
        let read = st.proof(1, read).flatten();
        if proof.is_some()
            && st
                .flow
                .as_ref()
                .is_some_and(|f| f.mark.is_some() && f.land(1))
        {
            let clean = async {
                let commits = remote.ws.commit_messages(&staged.main, &ask.head).await?;
                crate::closing::check(self.full_repo, ask.task(), &commits)?;
                crate::hygiene::check(&remote.ws, staged).await?
            };
            st.proof(1, clean.await);
        }
        // Taken below, in the order of the lines. The review needs it here.
        let flow = st.flow.as_ref().filter(|f| f.mark.is_some());
        let need_tier = flow.is_none_or(|f| [1, 2, 3].iter().any(|&n| f.land(n) || f.join(n)));
        let tier = match &risk {
            Some((_, labels)) if need_tier => Some(
                remote
                    .landing_tier_snapshot(target, mark, labels, self.settings, self.scope, stage)
                    .await,
            ),
            _ => None,
        };
        let mut minimum = None;
        let tier = tier.map(|read| {
            let (assessed, text, questions) = read?;
            if let Err(e) = &assessed
                && text == settings
            {
                let gap = e.downcast_ref::<crate::tier::Shortfall>();
                minimum = gap.map(|gap| gap.minimum);
            }
            anyhow::Ok((assessed?, text, questions))
        });
        // Where the tier is unknown, the review is required.
        let waived = match &tier {
            Some(Ok((tier, read, _))) if !tier.review_receipt && *read == settings => {
                Some(tier.tier)
            }
            _ => None,
        };
        let mut review = None;
        if let Some(facts) = &facts {
            // Unread labels are not `unknown`, which a rule can accept: without
            // the document the review is not judged and a finding ends nothing.
            let judged = names.map(|_| judged(rules, facts, &self.limits));
            let open = facts.unanswered_finding(rules, judged.as_ref());
            if let Some(judged) = judged {
                let unread = matches!(judged.outcome, Outcome::Unreadable(_))
                    .then(|| format!("the review is not judged: {}", judged.shown(&self.limits)));
                let revision = judged.revision;
                review = st.proof(2, required(rules, facts, judged, waived, &self.limits));
                if !st.needs(2) {
                    review = Some(Judgement {
                        revision,
                        outcome: Outcome::Skipped,
                        judged: None,
                    });
                }
                if let Some(waiver) = review.as_ref().filter(|_| waived.is_some()) {
                    st.says(2, &waiver.shown(&self.limits).to_string());
                }
                if let Some(head) = review.as_ref().and_then(Judgement::mended) {
                    st.says(2, &crate::review_judge::show::mended(head));
                }
                if let Some(why) = unread {
                    st.take::<()>(1, Err(anyhow::Error::msg(why)));
                }
            }
            // Judge findings independently of receipt coverage (#3388).
            if let Some(open) = open {
                let why = format!("review findings at EVT {}", open.at);
                // An answer that saw an older main waits for its next review.
                if names.is_some() && open.old_main {
                    // An earlier clean fills the stage, and yet a later one is
                    // missing. This only states it: the coordinator tells the
                    // controller, and requests no review yet (#3551).
                    let lacks = format!(
                        "missing: a clean review of the current main after the findings at EVT {}",
                        open.at
                    );
                    st.proof::<()>(2, Err(anyhow::Error::msg(lacks)));
                }
                let e = if names.is_none() || open.old_main {
                    anyhow::Error::msg(why)
                } else {
                    ends(Status::Fails, "findings", "BLOCKED", why)
                };
                st.open_finding(e);
            }
        }
        // Whatever the review lacks, a freeze is shown beside it.
        let now = hub.clock().now();
        let unfrozen = match &policy {
            Ok(rules) => require_unfrozen(rules, target.repo, now),
            Err(why) => Err(anyhow::anyhow!("holds unread: {why}")),
        };
        st.proof(7, unfrozen);
        // A shared pass covers the whole tip, even for members omitting tested.
        // Check deployment eligibility before admission and again at dispatch.
        // An unsupported member must not poison the rest of the queue.
        let gate = match stage {
            Stage::Single if !st.needs(5) => Ok((Vec::new(), Vec::new(), Vec::new())),
            Stage::Single => {
                self.passes(hub, remote, target, staged, &originals, cutoff, &file)
                    .await
            }
            Stage::Unasked { .. } if !st.needs(5) => Ok((Vec::new(), Vec::new(), Vec::new())),
            Stage::Unasked { .. } => Err(on(5, "the gate has not been asked")),
            Stage::Member { .. } => match train {
                work if !st.needs(5) && work.is_none_or(|w| w.passes.is_empty()) => {
                    ungated_target(remote, staged)
                        .await
                        .map(|unit| (vec![unit], Vec::new(), Vec::new()))
                        .map_err(|e| on(1, format!("cannot record deployment: {e:#}")))
                }
                None => Err(on(5, "waiting for the train gate")),
                Some(work) if work.passes.is_empty() && st.needs(5) => {
                    Err(on(5, "tested is required again"))
                }
                Some(work) => {
                    self.member_passes(remote, target, staged, &file, stage, work)
                        .await
                }
            },
        };
        if let Some((_, labels)) = &risk
            && let Err(e) = require_no_wait(&labels.pr.current, self.wait_labels)
        {
            let tested = gate.as_ref().is_ok_and(|(_, passes, _)| !passes.is_empty());
            // One that needs no tests starts no gate. The train sees to a group that does.
            if tested || self.started || !st.needs(5) {
                st.waits = st.heeds(7).then(|| e.to_string());
            } else {
                st.proof::<()>(7, Err(e));
            }
        }
        let gate = st.take(5, gate);
        if !st.needs(5) && train.is_none() {
            // Standing only. A v5 write always goes through dispatch_train.
            st.says(5, "testing not required");
        }
        let bases = gate.iter().flat_map(|(_, _, bases)| bases.iter().flatten());
        let mains: BTreeSet<_> = bases.map(Base::name).collect();
        if !mains.is_empty() {
            let mains = mains.into_iter().collect::<Vec<_>>().join(", ");
            let why = format!("ok: passed on {mains}, and its inputs are the same now");
            st.says(5, &why);
        }
        let tier = match tier {
            Some(Ok((assessment, text, questions))) => {
                st.proof(7, questions);
                Some((assessment, text))
            }
            other if st.flow.as_ref().is_some_and(|f| f.mark.is_some()) => {
                if let Some((_, labels)) = &risk {
                    st.proof(7, crate::tier::owner_questions(&file, target.repo, labels));
                }
                if let Some(Err(e)) = other {
                    unmet_tier(&mut st, &e);
                } else {
                    st.proof(3, Ok(()));
                }
                None
            }
            Some(Err(e)) => st.take(1, Err(e)),
            None => None,
        };
        let current =
            async { crate::tier::require_current(self.events, self.passed, current_evt.await?) };
        st.take(1, current.await);
        if let Some((tier, tier_settings)) = &tier {
            if *tier_settings != settings {
                st.take::<()>(1, Err(anyhow::anyhow!("landing settings changed")));
            }
            let bar = match tier.bar {
                // Review and sign-off are separate proofs under flow.
                Some(crate::tier::Bar::Architect) => facts
                    .as_ref()
                    .context("the evidence for the architect bar is unread")
                    .and_then(Checked::require_signoff),
                // evt.forge.review.v1 cannot establish that an approval still stands (#2960).
                Some(crate::tier::Bar::Owner) => {
                    Err(anyhow::anyhow!("current owner approval required"))
                }
                None => Ok(()),
            };
            st.proof(3, bar);
        }
        let mut subjects: risk::Issues = [target.issue, target.pr]
            .map(|n| (risk::short(target.repo), n))
            .into();
        if let Some((_, labels)) = &risk {
            subjects.extend(labels.subjects.iter().cloned());
        }
        let questions = if st
            .flow
            .as_ref()
            .is_some_and(|f| f.mark.is_some() && !f.land(7) && !f.join(7))
        {
            None
        } else {
            st.proof(7, owners.clear(hub, &subjects).await)
        };
        if risk.is_none() {
            let unread = anyhow::anyhow!("the labels of the pull request are unknown");
            st.take::<()>(7, Err(unread));
        }
        let bar = st.needs(3)
            && tier
                .as_ref()
                .is_some_and(|(tier, _)| tier.bar == Some(crate::tier::Bar::Architect));
        let merge = async {
            if let (Some(s), Stage::Member { merge, .. }) = (survey, stage) {
                ensure!(merge == staged.merge, "staged merge changed");
                return crate::tier::check_target_refs(target, mark, stage, |name| {
                    Ok(s.refs.get(name).cloned())
                });
            }
            ensure!(
                remote.verify_target(target, mark, stage).await? == staged.merge,
                "staged merge changed"
            );
            Ok(())
        };
        let unmoved = st.take(6, merge.await).is_some();
        let same = std::fs::read_to_string(self.settings).is_ok_and(|s| s == settings);
        if !same {
            st.take::<()>(1, Err(anyhow::anyhow!("landing settings changed")));
        }
        if let (Some(tier), Some((at, _)), true) = (minimum, &risk, unmoved && same) {
            st.minimum = Some(Minimum {
                tier,
                main: staged.main.clone(),
                risk: at.clone(),
            });
        }
        let asked = self.asked.map_err(|why| anyhow::anyhow!("{why}"));
        if let (Some(asked), Some((risk, _))) = (st.take(6, asked), &risk) {
            st.receiver_coverage(risk, &asked.issues);
        }
        let (
            Some(facts),
            Some(mut review),
            Some((targets, passes, bases)),
            Some(flow),
            Some((risk, _)),
            None,
        ) = (facts, review, gate, st.flow.as_ref(), risk, &st.first)
        else {
            return (st, None);
        };
        review.judged = flow.judged.clone();
        let library = self
            .scope
            .iter()
            .any(|s| *s == format!("libs/{}/", self.unit));
        let decision = Decision {
            snapshot,
            signoff: bar.then_some(facts.signed).flatten(),
            flow: flow.clone(),
            full_train: rules.is_ok_and(|doc| doc.full_train(target.repo)),
            review,
            above_predecessor,
            targets,
            library,
            passes,
            bases,
            read,
            bar,
            settings,
            questions,
            risk,
            holds,
            limits: self.limits,
        };
        st.take(5, decision.verify_work(hub).await);
        let ruled = decision.verify_rules(hub, &facts).await;
        if st.take(2, ruled).is_none() {
            let why = "the review is not judged by the rules of now";
            st.take::<()>(1, Err(anyhow::anyhow!(why)));
        }
        if st.first.is_some() {
            return (st, None);
        }
        (st, Some((decision, facts)))
    }

    fn read_settings(&self) -> Result<(String, Value)> {
        let text = std::fs::read_to_string(self.settings)?;
        let file = toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid landing TOML"))?;
        Ok((text, file))
    }

    /// A review by a family that wrote the change causes a Git read only if a stage of
    /// the rule for this change could use it: what it names could stop a landing that
    /// needs nothing of it (#3512). Without `names` no rule is judged.
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn facts<'f, 'a: 'f>(
        &'f self,
        remote: &'f Remotes,
        target: Target<'a>,
        names: Option<&'f [String]>,
        originals: &'f [&'f Message],
        cutoff: VisitCutoff,
        file: &'f Value,
        policy: Result<&'f PolicyDoc, &'f str>,
        stage: Stage<'f>,
        read: Option<(&'f contract_read::Read, contract_read::Present)>,
    ) -> futures::future::BoxFuture<'f, Result<Checked<'a>>> {
        Box::pin(facts_inner(
            self.asked.ok(),
            self.limits,
            self.revoked,
            remote,
            target,
            names,
            originals,
            cutoff,
            file,
            policy,
            stage,
            read,
        ))
    }

    /// Work out again what this member has to prove, and take it from the shared gate.
    #[inline(never)]
    fn member_passes<'f>(
        &'f self,
        remote: &'f Remotes,
        target: Target<'f>,
        staged: &'f Staged,
        file: &'f Value,
        stage: Stage<'f>,
        work: &'f super::TrainWork,
    ) -> futures::future::BoxFuture<'f, Result<GatePasses>> {
        Box::pin(member_passes_inner(
            self.unit,
            self.checks,
            remote,
            target,
            staged,
            file,
            stage,
            work,
        ))
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn passes<'f>(
        &'f self,
        hub: &'f dyn Hub,
        remote: &'f Remotes,
        target: Target<'f>,
        staged: &'f Staged,
        originals: &'f [&'f Message],
        cutoff: VisitCutoff,
        file: &'f Value,
    ) -> futures::future::BoxFuture<'f, Result<GatePasses>> {
        Box::pin(passes_inner(
            self.unit,
            self.checks,
            self.work,
            hub,
            remote,
            target,
            staged,
            originals,
            cutoff,
            file,
        ))
    }
}

#[allow(clippy::too_many_arguments)]
async fn facts_inner<'a>(
    asked: Option<&Asked>,
    limits: Limits,
    gate_revoked: &(dyn Fn(&str, u64) -> bool + Sync),
    remote: &Remotes,
    target: Target<'a>,
    names: Option<&[String]>,
    originals: &[&Message],
    cutoff: VisitCutoff,
    file: &Value,
    policy: Result<&PolicyDoc, &str>,
    stage: Stage<'_>,
    read: Option<(&contract_read::Read, contract_read::Present)>,
) -> Result<Checked<'a>> {
    let broken = |at: String| anyhow::Error::new(Broken(at));
    ensure!(
        full_head(target.main) && remote.ws.commit_exists(target.main).await?,
        "missing staged main"
    );
    let published = match stage {
        Stage::Single | Stage::Unasked { .. } => target.main,
        Stage::Member { base, .. } => base,
    };
    let links = merged::links(&remote.ws, target, originals, published).await?;
    let chain = Writers::trace(&target, originals, &links).map_err(broken)?;
    let mut on_main = BTreeSet::from([target.main]);
    prove_ancestors(
        remote,
        target.main,
        [target.head].into_iter().chain(chain.bases()),
        &mut on_main,
    )
    .await?;
    let author = chain.author().clone();
    let writers = chain
        .prove(&target, |s| on_main.contains(s))
        .map_err(broken)?;
    let global = crate::tier::global_paths(file, target.repo)?;
    let listed = revocations(file)?;
    // A writer's own signoff must never cause a Git read.
    let revoked = |sender: &str, seq| gate_revoked(sender, seq) || listed(sender, seq);
    let reviews =
        reviews(target, originals, &writers, cutoff, revoked).map_err(anyhow::Error::msg)?;
    let mut mains = BTreeMap::new();
    let build = |on_main: &BTreeSet<&str>, mains: &BTreeMap<&str, MainFact>| {
        Checked::from_originals(
            target,
            names.unwrap_or_default(),
            writers.clone(),
            reviews.clone(),
            |s| on_main.contains(s),
            |s| {
                let fact = mains
                    .get(s)
                    .cloned()
                    .unwrap_or_else(|| MainFact::NotCarried("unverified review".into()));
                match stage {
                    Stage::Member { base, .. } if s == base => fact.published(),
                    _ => fact,
                }
            },
        )
    };
    // First the others: a stage can exclude the families that signed off.
    let others = reviews.eligible.iter();
    let others = others.filter(|r| !r.by_writer_family(&writers));
    prove_ancestors(
        remote,
        target.main,
        others.filter_map(Review::base),
        &mut on_main,
    )
    .await?;
    let early = build(&on_main, &mains);
    let rule = names.map(|_| judge_with(policy, &early.change, &[], &limits));
    let usable = |old_main| {
        rule.as_ref().map_or_else(BTreeSet::new, |rule| {
            early.usable_by_writer_family(policy, rule, old_main)
        })
    };
    let mut own = usable(false);
    let credible = || {
        let all = reviews.eligible.iter();
        all.filter(|r| !r.by_writer_family(&writers) || own.contains(&r.seq()))
    };
    prove_ancestors(
        remote,
        target.main,
        credible().filter_map(Review::base),
        &mut on_main,
    )
    .await?;
    // One proof per distinct reviewed main, scoped to this gate pass.
    // The judge still decides independently for each original and stage.
    for reviewed in credible().filter_map(|r| r.reviewed_main(|s| on_main.contains(s))) {
        if reviewed != target.main && !mains.contains_key(reviewed) {
            let fact =
                main_carries(&remote.ws, target.head, reviewed, target.main, &global).await?;
            mains.insert(reviewed, fact);
        }
    }
    let mut facts = build(&on_main, &mains).with_unread_bases(&own);
    if let Some(open) = facts
        .unanswered_finding(policy, rule.as_ref())
        .filter(|open| !open.old_main)
    {
        // An open finding stops the landing. Whether it waits for a review of this main
        // (#3526) can depend on the base of one that no stage can use.
        let later = usable(true);
        let later = reviews
            .eligible
            .iter()
            .filter(|r| r.seq() > open.at && later.contains(&r.seq()));
        own.extend(later.clone().map(Review::seq));
        prove_ancestors(
            remote,
            target.main,
            later.filter_map(Review::base),
            &mut on_main,
        )
        .await?;
        facts = build(&on_main, &mains).with_unread_bases(&own);
    }
    // The exact reviews can only settle the rule if the last stage
    // was asked for after the designer's read.
    let mark_early = |facts: &mut Checked<'_>| {
        if let Some((read, present)) = read {
            facts.early = contract_read::early(target, originals, present, read, &facts.receipts);
        }
    };
    mark_early(&mut facts);
    if let (Some(asked), Some(rule)) = (asked, rule.as_ref())
        && links.contains_key(target.head)
        && !judged(policy, &facts, &limits).holds()
    {
        merged::extend(
            &remote.ws, originals, &writers, &links, &global, revoked, asked, policy, rule,
            &mut facts,
        )
        .await;
        mark_early(&mut facts);
    }
    if let (Some(asked), Some(rule)) = (asked, rule.as_ref())
        && !judged(policy, &facts, &limits).holds()
    {
        let steps = mended::Steps {
            author: &author,
            merges: &links,
        };
        let train = matches!(stage, Stage::Member { .. }).then_some(published);
        mended::extend(
            &remote.ws, originals, &writers, steps, &global, revoked, asked, policy, rule, train,
            &mut facts,
        )
        .await;
        mark_early(&mut facts);
    }
    Ok(facts)
}

#[allow(clippy::too_many_arguments)]
async fn member_passes_inner(
    unit: &str,
    checks: Option<&Path>,
    remote: &Remotes,
    target: Target<'_>,
    staged: &Staged,
    file: &Value,
    stage: Stage<'_>,
    work: &super::TrainWork,
) -> Result<GatePasses> {
    let source = Source {
        ws: &remote.ws,
        file,
        repo: target.repo,
        staged,
        checks,
    };
    let targets = if plan::whole(plan::rows(file, target.repo)) {
        Box::pin(source.targets(unit)).await?
    } else {
        let paths = remote.landing_changes(target, &staged.merge, stage).await?;
        Box::pin(source.member_targets(unit, &paths)).await?
    };
    let (pinned, passes) = work.of(staged)?;
    ensure!(targets == pinned, "train gate plan changed");
    let bases = vec![None; passes.len()];
    Ok((targets, passes, bases))
}

#[allow(clippy::too_many_arguments)]
async fn passes_inner(
    unit: &str,
    checks: Option<&Path>,
    works: &Works,
    hub: &dyn Hub,
    remote: &Remotes,
    target: Target<'_>,
    staged: &Staged,
    originals: &[&Message],
    cutoff: VisitCutoff,
    file: &Value,
) -> Result<GatePasses> {
    let source = Source {
        ws: &remote.ws,
        file,
        repo: target.repo,
        staged,
        checks,
    };
    let targets = Box::pin(source.targets(unit)).await?;
    let needed: usize = targets.iter().map(|t| t.platforms.len()).sum();
    ensure!(needed == works.len(), "incomplete platform plan");
    let at = |seq| {
        let event = originals
            .iter()
            .copied()
            .find(|e| e.place.seq == seq)
            .context("missing gate event")?;
        ensure!(
            current_visit(event, originals, cutoff.after(), cutoff.moved()),
            "gate work predates current PR visit"
        );
        Ok::<_, anyhow::Error>(event)
    };
    let change = match unit {
        plan::REPOSITORY => Some(Change::read(&remote.ws, staged).await?),
        _ => None,
    };
    let target_names: Vec<String> = targets.iter().map(|t| t.unit.clone()).collect();
    let past = Past::for_targets(&remote.ws, staged, target_names, &[]);
    let (mut passes, mut bases) = (Vec::new(), Vec::new());
    let each = targets
        .iter()
        .flat_map(|t| t.platforms.iter().map(move |p| (&t.unit, p)))
        .collect::<Vec<_>>();
    for (unit, platform) in each {
        let work = works.get(&(unit.clone(), platform.clone()));
        let work = work.context("missing gate platform")?;
        // Worked out again at each check, as the targets are.
        let (main, tree) = match &work.base {
            Some(base) => {
                past.require(base).await?;
                ensure!(
                    at(work.build)?.body["tree"] == *base.tree,
                    "the build states another tree"
                );
                (base.main.as_str(), &base.tree)
            }
            None => (target.main, &staged.tree),
        };
        let want = Want {
            target: Target { main, ..target },
            unit,
            platform,
            tree,
            build_recipe: work.build_recipe,
            test_recipe: work.test_recipe,
            packed: &work.packed,
            change: change.as_ref(),
        };
        passes.push(
            want.verdict_state(hub, at(work.build)?, at(work.verdict)?)
                .await?,
        );
        bases.push(work.base.clone());
    }
    Ok((targets, passes, bases))
}

/// A tier needed only to join cannot veto landing singly.
pub(crate) fn unmet_tier(st: &mut Standing, e: &anyhow::Error) {
    for item in 1..=3 {
        let error = match e.downcast_ref::<crate::tier::Shortfall>() {
            Some(gap) => anyhow::Error::new(gap.clone()),
            None => anyhow::anyhow!("{e}"),
        };
        st.proof::<()>(item, Err(error));
    }
}

#[inline(never)]
fn ungated_target<'f>(
    remote: &'f Remotes,
    staged: &'f Staged,
) -> futures::future::BoxFuture<'f, Result<GateUnit>> {
    Box::pin(ungated_target_inner(remote, staged))
}

async fn ungated_target_inner(remote: &Remotes, staged: &Staged) -> Result<GateUnit> {
    let ws = &remote.ws;
    let files = crate::evidence::carry::files(ws, &staged.main, &staged.merge, false).await?;
    let names = super::landed::deployable(ws, &staged.merge, &files).await?;
    let mut units = super::landed::ungated(ws, &staged.merge, staged.pr, &names).await?;
    Ok(units.pop().unwrap_or_else(|| GateUnit {
        unit: plan::REPOSITORY.into(),
        platforms: Vec::new(),
    }))
}

/// The gate's platforms by the protected settings.
pub(crate) fn platforms(file: &Value, repo: &str, unit: &str) -> Result<Vec<String>> {
    let row = &file["github"]["gate"][repo]["units"][unit];
    let platforms: Vec<String> = serde_json::from_value(row["verdicts"].clone())
        .with_context(|| format!("no gate platforms set for unit {unit}"))?;
    // The row alone cannot prove a recipe omission. Even a no-builder
    // report needs current owner approval for a new record (#2960).
    if let Some(omissions) = row.get("left_out") {
        let omitted: Vec<String> = serde_json::from_value(omissions.clone())?;
        if let Some(platform) = omitted.first() {
            anyhow::bail!("unproved platform omission for {platform}");
        }
    }
    ensure!(!platforms.is_empty(), "incomplete platform plan");
    Ok(platforms)
}

type GatePasses = (Vec<GateUnit>, Vec<DispatchPass>, Vec<Option<Base>>);

enum ReadPath {
    Contract,
    Listed,
}

/// Classify a designer read from the merge and the owner's current read paths.
#[inline(never)]
fn read_needed<'f>(
    remote: &'f Remotes,
    target: Target<'f>,
    staged: &'f Staged,
    file: &'f Value,
    stage: Stage<'f>,
    flow: bool,
) -> futures::future::BoxFuture<'f, Result<Option<ReadPath>>> {
    Box::pin(read_needed_inner(remote, target, staged, file, stage, flow))
}

async fn read_needed_inner(
    remote: &Remotes,
    target: Target<'_>,
    staged: &Staged,
    file: &Value,
    stage: Stage<'_>,
    flow: bool,
) -> Result<Option<ReadPath>> {
    let listed = crate::tier::read_paths(file, target.repo)?;
    if listed.is_empty() && !flow {
        return Ok(None);
    }
    let paths = remote.landing_paths(target, &staged.merge, stage).await?;
    // Test planning may have no row for contracts, or a repository
    // fallback. The designer read follows the actual changed paths.
    if flow && paths.iter().any(|path| path.starts_with("contracts/")) {
        return Ok(Some(ReadPath::Contract));
    }
    Ok(crate::tier::touches(&paths, &listed).then_some(ReadPath::Listed))
}

/// Restatements have their own build/run IDs. Re-enveloping a previous
/// statement cannot renew it for the returning head.
pub(crate) fn current_visit(
    event: &Message,
    originals: &[&Message],
    after: u64,
    moved: Option<hgl_ai_kit::Time>,
) -> bool {
    let current = |m| crate::evidence::in_visit(m, after, moved);
    current(event)
        && !originals
            .iter()
            .take_while(|m| m.place.seq < event.place.seq)
            .any(|m| {
                !current(m)
                    && m.env.sender == event.env.sender
                    && m.env.kind == event.env.kind
                    && m.body["id"] == event.body["id"]
            })
}

// crates/gh/src/gate/owner_questions.rs and Thread::open_question_issue.
// The subjects are the PR, its task and, by the risk document, every issue
// that landing it closes.
const PREFIX: &str = "doc.owner.thread.";

/// One caught-up snapshot per collect, shared by all train members.
/// A new collect keeps the subscription but can never return the previous snapshot.
#[derive(Default)]
pub(super) struct Owners {
    held: Arc<tokio::sync::OnceCell<Held>>,
    docs: tokio::sync::OnceCell<HeldDocs>,
    checked: tokio::sync::OnceCell<Arc<Questions>>,
    previous: Option<Arc<Questions>>,
}

impl Owners {
    pub(super) fn next(&self) -> Self {
        Self {
            held: self.held.clone(),
            previous: self.checked.get().cloned(),
            ..Self::default()
        }
    }

    async fn hold(&self, hub: &dyn Hub) -> Result<&Held> {
        Ok(self.held.get_or_try_init(|| hub.doc_hold(PREFIX)).await?)
    }

    async fn docs(&self, hub: &dyn Hub) -> Result<HeldDocs> {
        let held = self.hold(hub).await?;
        Ok(self.docs.get_or_try_init(|| held.newest()).await?.clone())
    }

    async fn clear(&self, hub: &dyn Hub, subjects: &risk::Issues) -> Result<Arc<Questions>> {
        let questions = self
            .checked
            .get_or_try_init(|| async {
                let docs = self.docs(hub).await?;
                if let Some(old) = &self.previous {
                    old.verify(&docs)?;
                }
                let questions = Questions::read(&docs)?;
                questions.verify(&self.hold(hub).await?.newest().await?)?;
                Ok::<_, anyhow::Error>(Arc::new(questions))
            })
            .await?;
        ensure!(
            questions.open.is_disjoint(subjects),
            "open owner question on PR, task or closing issue"
        );
        Ok(questions.clone())
    }
}

#[derive(Debug, PartialEq, Eq, Default)]
struct Questions {
    revisions: BTreeMap<String, Revision>,
    open: risk::Issues,
}

impl Questions {
    fn verify(&self, docs: &HeldDocs) -> Result<()> {
        ensure!(
            docs.keys().eq(self.revisions.keys()),
            "owner thread set changed during gate"
        );
        ensure!(
            docs.values()
                .map(|doc| &doc.revision)
                .eq(self.revisions.values()),
            "owner thread changed during gate"
        );
        Ok(())
    }

    fn read(docs: &HeldDocs) -> Result<Self> {
        let mut questions = Self::default();
        for (key, doc) in docs.iter() {
            questions.revisions.insert(key.clone(), doc.revision);
            let thread = &doc.value;
            let id = key
                .strip_prefix(PREFIX)
                .context("invalid owner thread key")?;
            ensure!(
                crate::schema::accepts("doc.owner.thread.v1", thread)
                    && thread["id"] == id
                    && id.starts_with("q-") == (thread["kind"] == "question"),
                "invalid owner thread"
            );
            if thread["kind"] != "question" || thread["state"] != "open" {
                continue;
            }
            let Some((repo, number)) = thread["issue"].as_str().and_then(|s| s.rsplit_once('#'))
            else {
                continue;
            };
            // Until we have the forge namespace, conservatively hold on a
            // qualified reference with the same repository name and number.
            if let Ok(n) = number.parse::<u64>() {
                questions.open.insert((risk::short(repo), n));
            }
        }
        Ok(questions)
    }
}

// Forge applies v2's blocking_threads rules. Only the latest original
// review or thread count at this PR and head can establish zero. A PR
// read's unresolved total does not distinguish blocking threads.
fn require_clear_threads(target: Target<'_>, originals: &[&Message]) -> Result<u64> {
    for m in originals.iter().rev() {
        let Some(a) = &m.env.about else { continue };
        if m.env.sender != "forge"
            || a.repo.as_deref() != Some(target.repo)
            || a.pr != Some(target.pr)
        {
            continue;
        }
        // Forge can publish the current count just before its push. A
        // snapshot from before another head cannot clear this visit.
        if m.env.kind == "evt.forge.pr"
            && (m.body["kind"] == "pull-request-closed"
                || a.head.as_deref().is_some_and(|head| head != target.head))
        {
            break;
        }
        if m.env.kind != "evt.forge.review" {
            continue;
        }
        // A delayed review describes the reviewed commit. A thread
        // snapshot for another head ends the previous visit.
        if a.head.as_deref() != Some(target.head) {
            if m.body["kind"] == "review" && a.head.as_deref().is_some_and(full_head) {
                continue;
            }
            break;
        }
        ensure!(
            m.env.v == 1
                && m.env.check().is_ok()
                && crate::schema::accepts("evt.forge.review.v1", &m.body),
            "invalid blocking thread evidence"
        );
        let count = m.body["blocking"]
            .as_u64()
            .context("unknown blocking thread count")?;
        if count > 0 {
            let why = format!("{count} blocking review threads");
            return Err(ends(Status::Fails, "unresolved", "BLOCKED", why));
        }
        return Ok(m.place.seq);
    }
    anyhow::bail!("missing blocking thread count")
}

// Prove only the validated writer chain and eligible review deltas. The
// staged main is immutable and its full history was fetched at staging.
async fn prove_ancestors<'a>(
    remote: &Remotes,
    main: &str,
    candidates: impl Iterator<Item = &'a str>,
    proven: &mut BTreeSet<&'a str>,
) -> Result<()> {
    let candidates: BTreeSet<_> = candidates
        .filter(|s| full_head(s) && !proven.contains(s))
        .collect();
    for sha in candidates {
        if remote.ws.is_ancestor(sha, main).await? {
            proven.insert(sha);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;
    use serde_json::json;

    #[tokio::test(start_paused = true)]
    async fn members_share_one_collect_and_the_next_fences_revisions_and_keys() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let owner = hub.connect("owner");
        let lander = hub.connect("lander");
        let key = "doc.owner.thread.q-0123abcd";
        let thread = json!({
            "id":"q-0123abcd","kind":"question","title":"choice","state":"open","issue":"demo#12",
            "seat":"seat-a","created_at":"20261127T100000Z","updated_at":"20261127T100000Z","seq":1
        });
        let rev = owner.doc_create(key, thread.clone()).await?;
        let owners = Owners::default();
        let first = owners.clear(&lander, &risk::Issues::new()).await?;
        let next = owner.doc_update(key, thread, rev).await?;
        let second = owners.clear(&lander, &risk::Issues::new()).await?;
        assert!(Arc::ptr_eq(&first, &second));
        let task = [("demo".to_owned(), 12)].into();
        assert!(owners.clear(&lander, &task).await.is_err());
        let changed = owners.next().docs(&lander).await?;
        assert_eq!(
            first.verify(&changed).unwrap_err().to_string(),
            "owner thread changed during gate"
        );
        owner.doc_delete(key, next).await?;
        let gone = owners.next().docs(&lander).await?;
        assert_eq!(
            first.verify(&gone).unwrap_err().to_string(),
            "owner thread set changed during gate"
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn owner_questions_cover_task_and_pr_and_reject_invalid_documents() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let owner = hub.connect("owner");
        let lander = hub.connect("lander");
        let subjects = [("demo", 12), ("demo", 34), ("tools", 7)];
        let subjects = subjects.map(|(repo, n)| (repo.to_owned(), n)).into();
        let owners = Owners::default();
        let check = async || owners.next().clear(&lander, &subjects).await;
        let mut thread = json!({
            "id":"q-0123abcd","kind":"question","title":"choice","state":"open",
            "seat":"seat-a","created_at":"20261127T100000Z","updated_at":"20261127T100000Z","seq":1
        });
        let key = "doc.owner.thread.q-0123abcd";
        let mut rev = owner.doc_create(key, thread.clone()).await?;
        check().await?;
        for (issue, blocked) in [
            ("DEMO#12", true),
            ("demo#34", true),
            ("team/demo#12", true),
            ("other#12", false),
            ("acme/tools#7", true),
            ("demo#7", false),
            ("demo#35", false),
            ("another topic", false),
        ] {
            thread["issue"] = json!(issue);
            rev = owner.doc_update(key, thread.clone(), rev).await?;
            assert_eq!(check().await.is_err(), blocked, "{issue}");
        }
        thread["issue"] = json!("demo#12");
        for state in ["answered", "withdrawn", "closed"] {
            thread["state"] = json!(state);
            rev = owner.doc_update(key, thread.clone(), rev).await?;
            let read = hub.gate(&format!("get:{key}"));
            tokio::select! {
                result = check() => { result?; },
                () = read.reached() => panic!("reread a closed owner thread"),
            }
        }
        thread["kind"] = json!("conversation");
        thread["state"] = json!("open");
        thread["id"] = json!("c-89ab4567");
        owner
            .doc_create("doc.owner.thread.c-89ab4567", thread.clone())
            .await?;
        check().await?;
        for invalid in [thread, json!({"id":"q-0123abcd"})] {
            rev = owner.doc_update(key, invalid, rev).await?;
            assert_eq!(
                check().await.unwrap_err().to_string(),
                "invalid owner thread"
            );
        }
        Ok(())
    }
    #[test]
    fn an_empty_list_cannot_prove_no_hold() {
        assert!(require_unheld(&[], &[]).is_err());
        assert!(require_unheld(&[], &[" ".into()]).is_err());
    }

    #[test]
    fn a_wait_label_is_matched_in_whatever_case_and_an_empty_list_has_none() {
        let on = ["bug".into(), "Later".into()];
        let why = require_no_wait(&on, &["later".into()]).unwrap_err();
        assert_eq!(why.to_string(), "no new gate under the label Later");
        assert!(require_no_wait(&on, &["hold".into()]).is_ok());
        assert!(require_no_wait(&on, &[]).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_revision_change_before_the_push_requires_another_judgement() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let rules = hub.connect("rules");
        let lander = hub.connect("lander");
        let rev = rules
            .doc_create(PolicyDoc::RULES, serde_json::json!({}))
            .await?;
        same_revision(&lander, Some(rev.0)).await?;
        rules
            .doc_update(PolicyDoc::RULES, serde_json::json!({"flow":[]}), rev)
            .await?;
        assert!(same_revision(&lander, Some(rev.0)).await.is_err());
        Ok(())
    }
}
