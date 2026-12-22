//! One unit, explicit platform verdicts and exact-head evidence. The test
//! peers supply scope, recipes, revocations and the current EVT position.
use super::{GateUnit, LandAsk, Remotes, Staged};
use crate::{
    builds::{DispatchPass, Want},
    evidence::{Checked, Review, Target, Writers, complete_originals, main_carries, reviews},
    git::full_head,
    review_facts::MainFact,
    review_judge::{Judgement, judge},
    review_policy::PolicyDoc,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Hub, Message};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub struct Work {
    pub build: u64,
    pub verdict: u64,
    pub build_recipe: u64,
    pub test_recipe: u64,
    pub packed: BTreeMap<String, String>,
}

pub struct Gate<'a> {
    pub events: &'a [Message],
    pub settings: &'a Path,
    pub scope: &'a [&'a str],
    pub unit: &'a str,
    pub work: &'a BTreeMap<String, Work>,
    pub revoked: &'a dyn Fn(&str, u64) -> bool,
}

#[derive(PartialEq, Eq)]
pub(super) struct Decision {
    pub review: Judgement,
    pub unit: GateUnit,
    passes: Vec<DispatchPass>,
    settings: String,
    questions: Questions,
}

async fn assess(hub: &dyn Hub, facts: &Checked<'_>) -> Result<(Judgement, PolicyDoc)> {
    let policy = PolicyDoc::read(hub).await;
    let review = facts.require_review(judge(
        policy.as_ref().map_err(String::as_str),
        &facts.change,
        &facts.receipts,
    ))?;
    let rules = policy.map_err(anyhow::Error::msg)?;
    require_unfrozen(&rules, facts.target.repo, hub.clock().now())?;
    Ok((review, rules))
}

fn require_unfrozen(rules: &PolicyDoc, repo: &str, now: hgl_ai_kit::Time) -> Result<()> {
    ensure!(
        !rules.frozen(repo, now),
        "repository frozen at rules r{}",
        rules.revision()
    );
    Ok(())
}

impl Decision {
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
        let (current, rules) = assess(hub, facts).await?;
        ensure!(
            current == self.review,
            "rules changed during gate ({current})"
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
    ) -> Result<PolicyDoc> {
        self.questions.verify(hub).await?;
        let rules = self.verify_rules(hub, facts).await?;
        self.verify_work(hub).await?;
        self.verify_settings(settings)?;
        Ok(rules)
    }

    /// The second collect, after the lease refresh and the EVT tail read.
    /// Each revision is per document and only rises, so if this pass reads
    /// every revision [Self::before_acceptance] compared, all of them held
    /// at the tail read, the fixture's evidence snapshot. A write during any
    /// earlier read is seen here. A later write can still precede the Git
    /// commit; only a receiver that serializes it with the commit can fence
    /// it (#2962).
    pub(super) async fn unchanged(&self, hub: &dyn Hub) -> Result<()> {
        self.questions.verify(hub).await?;
        ensure!(
            PolicyDoc::current_revision(hub).await? == self.review.revision,
            "rules changed during gate"
        );
        self.verify_work(hub).await
    }

    /// No await between these local checks and submission.
    pub(super) fn settled(
        &self,
        settings: &Path,
        rules: &PolicyDoc,
        repo: &str,
        now: hgl_ai_kit::Time,
    ) -> Result<()> {
        require_unfrozen(rules, repo, now)?;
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

impl Gate<'_> {
    pub(super) async fn check<'a>(
        &self,
        hub: &dyn Hub,
        remote: &Remotes,
        ask: &'a LandAsk,
        staged: &'a Staged,
        mark: &str,
        current_evt: impl AsyncFnOnce() -> Result<u64>,
    ) -> Result<(Decision, Checked<'a>)> {
        ensure!(
            ask.pr == staged.pr && ask.head == staged.head,
            "queue target changed"
        );
        let target = Target {
            repo: &ask.repo,
            pr: ask.pr,
            issue: ask.task(),
            head: &ask.head,
            main: &staged.main,
        };
        let originals = complete_originals(self.events).map_err(anyhow::Error::msg)?;
        require_clear_threads(target, &originals)?;
        let labels = crate::tier::from_originals(target, &originals)?;
        let after = labels.after;
        let chain = Writers::trace(&target, &originals).map_err(anyhow::Error::msg)?;
        ensure!(
            full_head(target.main) && remote.ws.commit_exists(target.main).await?,
            "missing staged main"
        );
        let mut on_main = BTreeSet::from([target.main]);
        prove_ancestors(
            remote,
            target.main,
            [target.head].into_iter().chain(chain.root),
            &mut on_main,
        )
        .await?;
        let writers = chain
            .prove(&target, |s| on_main.contains(s))
            .map_err(anyhow::Error::msg)?;
        // A writer's own signoff must never cause a Git read.
        let reviews = reviews(target, &originals, &writers, after, self.revoked)
            .map_err(anyhow::Error::msg)?;
        prove_ancestors(
            remote,
            target.main,
            reviews.eligible.iter().filter_map(Review::base),
            &mut on_main,
        )
        .await?;
        let settings = std::fs::read_to_string(self.settings)?;
        let file: Value =
            toml::from_str(&settings).map_err(|_| anyhow::anyhow!("invalid landing TOML"))?;
        let global = crate::tier::global_paths(&file, target.repo)?;
        // One proof per distinct reviewed main, scoped to this gate pass.
        // The judge still decides independently for each original and stage.
        let mut mains = BTreeMap::new();
        for reviewed in reviews
            .eligible
            .iter()
            .filter_map(|r| r.reviewed_main(|s| on_main.contains(s)))
        {
            if reviewed != target.main && !mains.contains_key(reviewed) {
                let fact =
                    main_carries(&remote.ws, target.head, reviewed, target.main, &global).await?;
                mains.insert(reviewed, fact);
            }
        }
        let facts = Checked::from_originals(
            target,
            &originals,
            writers,
            reviews,
            |s| on_main.contains(s),
            |s| {
                mains
                    .get(s)
                    .cloned()
                    .unwrap_or_else(|| MainFact::NotCarried("unverified review".into()))
            },
        );
        let (review, _) = assess(hub, &facts).await?;

        let row = &file["github"]["gate"][&ask.repo]["units"][self.unit];
        let platforms: Vec<String> = serde_json::from_value(row["verdicts"].clone())?;
        // The row alone cannot prove a recipe omission. Even a no-builder
        // report needs current owner approval for a new record (#2960).
        if let Some(omissions) = row.get("left_out") {
            let omitted: Vec<String> = serde_json::from_value(omissions.clone())?;
            if let Some(platform) = omitted.first() {
                anyhow::bail!("unproved platform omission for {platform}");
            }
        }
        ensure!(
            !platforms.is_empty() && platforms.len() == self.work.len(),
            "incomplete platform plan"
        );
        let at = |seq| {
            let event = originals
                .iter()
                .copied()
                .find(|e| e.place.seq == seq)
                .context("missing gate event")?;
            // Restatements have their own build/run IDs. Re-enveloping a
            // previous statement cannot renew it for the returning head.
            ensure!(
                seq > after
                    && !originals
                        .iter()
                        .take_while(|m| m.place.seq <= after)
                        .any(|m| m.env.sender == event.env.sender
                            && m.env.kind == event.env.kind
                            && m.body["id"] == event.body["id"]),
                "gate work predates current PR visit"
            );
            Ok::<_, anyhow::Error>(event)
        };
        let mut passes = Vec::new();
        for platform in &platforms {
            let work = self.work.get(platform).context("missing gate platform")?;
            let want = Want {
                target: facts.target,
                unit: self.unit,
                platform,
                tree: &staged.tree,
                build_recipe: work.build_recipe,
                test_recipe: work.test_recipe,
                packed: &work.packed,
            };
            passes.push(
                want.verdict_state(hub, at(work.build)?, at(work.verdict)?)
                    .await?,
            );
        }
        let (tier, tier_settings) = remote
            .landing_tier_snapshot(target, mark, &labels, self.settings, self.scope)
            .await?;
        crate::tier::require_current(self.events, current_evt().await?)?;
        ensure!(tier_settings == settings, "landing settings changed");
        match tier.bar {
            // The judgement above already requires the separate clean review.
            Some(crate::tier::Bar::Architect) => facts.require_signoff()?,
            // evt.forge.review.v1 cannot establish that an approval still stands (#2960).
            Some(crate::tier::Bar::Owner) => anyhow::bail!("current owner approval required"),
            None => {}
        }
        let questions = require_clear_questions(hub, target).await?;
        ensure!(
            remote.verify_target(target, mark).await? == staged.merge,
            "staged merge changed"
        );
        ensure!(
            settings == std::fs::read_to_string(self.settings)?,
            "landing settings changed"
        );
        let decision = Decision {
            review,
            unit: GateUnit {
                unit: self.unit.into(),
                platforms,
            },
            passes,
            settings,
            questions,
        };
        decision.verify_work(hub).await?;
        decision.verify_rules(hub, &facts).await?;
        Ok((decision, facts))
    }
}

// crates/gh/src/gate/owner_questions.rs and Thread::open_question_issue.
// v1 supplies the PR and bound task. Full closing-issue scope needs #2930.
const PREFIX: &str = "doc.owner.thread.";

#[derive(Debug, PartialEq, Eq)]
struct Questions(BTreeMap<String, hgl_ai_kit::hub::Revision>);

impl Questions {
    async fn verify(&self, hub: &dyn Hub) -> Result<()> {
        for (key, revision) in &self.0 {
            ensure!(
                hub.doc_get(key)
                    .await?
                    .is_some_and(|d| d.revision == *revision),
                "owner thread changed during gate"
            );
        }
        let keys: BTreeSet<_> = hub.doc_keys(PREFIX).await?.into_iter().collect();
        ensure!(
            keys.iter().eq(self.0.keys()),
            "owner thread set changed during gate"
        );
        Ok(())
    }
}

async fn require_clear_questions(hub: &dyn Hub, target: Target<'_>) -> Result<Questions> {
    let mut questions = Questions(BTreeMap::new());
    for key in hub.doc_keys(PREFIX).await? {
        let doc = hub.doc_get(&key).await?.context("missing owner thread")?;
        questions.0.insert(key.clone(), doc.revision);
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
        let Some((repo, number)) = thread["issue"].as_str().and_then(|s| s.rsplit_once('#')) else {
            continue;
        };
        // Until we have the forge namespace, conservatively hold on a
        // qualified reference with the same repository name and number.
        let repo = repo.rsplit('/').next().unwrap_or_default();
        if repo.eq_ignore_ascii_case(target.repo)
            && number
                .parse::<u64>()
                .is_ok_and(|n| n == target.issue || n == target.pr)
        {
            anyhow::bail!("open owner question on PR or task");
        }
    }
    questions.verify(hub).await?;
    Ok(questions)
}

// Forge applies v2's blocking_threads rules. Only the latest original
// review or thread count at this PR and head can establish zero. A PR
// read's unresolved total does not distinguish blocking threads.
fn require_clear_threads(target: Target<'_>, originals: &[&Message]) -> Result<()> {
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
        ensure!(count == 0, "{count} blocking review threads");
        return Ok(());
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
    async fn owner_questions_cover_task_and_pr_and_reject_invalid_documents() -> Result<()> {
        let (hub, _) = MemoryHub::scripted();
        let owner = hub.connect("owner");
        let lander = hub.connect("lander");
        let target = Target {
            repo: "demo",
            issue: 12,
            pr: 34,
            head: "",
            main: "",
        };
        let check = async || require_clear_questions(&lander, target).await;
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
            check().await?;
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
}
