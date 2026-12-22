//! One unit, explicit platform verdicts and exact-head evidence. The test
//! peers supply scope, recipes, revocations and the current EVT position.
use super::{GateUnit, LandAsk, Remotes, Staged};
use crate::{
    builds::{DispatchPass, Want},
    evidence::{Checked, Review, Target, Writers, complete_originals, reviews},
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
}

impl Gate<'_> {
    pub(super) async fn check(
        &self,
        hub: &dyn Hub,
        remote: &Remotes,
        ask: &LandAsk,
        staged: &Staged,
        mark: &str,
        current_evt: impl AsyncFnOnce() -> Result<u64>,
    ) -> Result<Decision> {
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
        let reviews =
            reviews(target, &originals, &writers, self.revoked).map_err(anyhow::Error::msg)?;
        prove_ancestors(
            remote,
            target.main,
            reviews.eligible.iter().filter_map(Review::base),
            &mut on_main,
        )
        .await?;
        let facts = Checked::from_originals(
            target,
            &originals,
            writers,
            reviews,
            |s| on_main.contains(s),
            |_| MainFact::NotCarried("requires current main".into()),
        );
        let assess = async || {
            let policy = PolicyDoc::read(hub).await;
            facts.require_review(judge(
                policy.as_ref().map_err(String::as_str),
                &facts.change,
                &facts.receipts,
            ))
        };
        let review = assess().await?;

        let settings = std::fs::read_to_string(self.settings)?;
        let file: Value =
            toml::from_str(&settings).map_err(|_| anyhow::anyhow!("invalid landing TOML"))?;
        let row = &file["github"]["gate"][&ask.repo]["units"][self.unit];
        let platforms: Vec<String> = serde_json::from_value(row["verdicts"].clone())?;
        ensure!(
            !platforms.is_empty()
                && platforms.len() == self.work.len()
                && row
                    .get("left_out")
                    .is_none_or(|a| a.as_array().is_some_and(Vec::is_empty)),
            "incomplete platform plan"
        );
        let at = |seq| {
            originals
                .iter()
                .copied()
                .find(|e| e.place.seq == seq)
                .context("missing gate event")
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
        let tier = remote
            .landing_tier(
                target,
                mark,
                self.events,
                self.settings,
                self.scope,
                current_evt,
            )
            .await?;
        if tier.bar == Some(crate::tier::Bar::Architect)
            && let Some(why) = facts.missing_signoff_reason()
        {
            anyhow::bail!(why);
        }
        ensure!(tier.bar.is_none(), "separate signoff required");
        ensure!(
            remote.verify_target(target, mark).await? == staged.merge,
            "staged merge changed"
        );
        ensure!(
            settings == std::fs::read_to_string(self.settings)?,
            "landing settings changed"
        );
        for pass in &passes {
            for (key, revision) in &pass.records {
                ensure!(
                    hub.doc_get(key)
                        .await?
                        .is_some_and(|d| d.revision == *revision),
                    "work changed during gate"
                );
            }
        }
        let current = assess().await?;
        ensure!(current == review, "rules changed during gate ({current})");
        Ok(Decision {
            review,
            unit: GateUnit {
                unit: self.unit.into(),
                platforms,
            },
            passes,
            settings,
        })
    }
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
        if m.env.kind == "evt.forge.pr" && m.body["kind"] == "pull-request-closed" {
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
