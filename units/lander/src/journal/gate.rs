//! One unit, explicit platform verdicts and exact-head evidence. The test
//! peers supply scope, recipes, revocations and the current EVT position.
use super::{GateUnit, LandAsk, Remotes, Staged};
use crate::{
    builds::{DispatchPass, Want},
    evidence::{Checked, Target, complete_originals},
    review_facts::MainFact,
    review_judge::{Judgement, judge},
    review_policy::PolicyDoc,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Hub, Message};
use serde_json::Value;
use std::{collections::BTreeMap, path::Path};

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
        let facts = Checked::check(
            target,
            self.events,
            |s| s == staged.main,
            |_| MainFact::NotCarried("requires current main".into()),
            self.revoked,
        )
        .map_err(anyhow::Error::msg)?;
        let policy = PolicyDoc::read(hub).await;
        let review = judge(
            policy.as_ref().map_err(String::as_str),
            &facts.change,
            &facts.receipts,
        );
        ensure!(review.holds(), "{review}");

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
        let originals = complete_originals(self.events).map_err(anyhow::Error::msg)?;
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
        ensure!(
            hub.doc_get("doc.rules.rules")
                .await?
                .is_some_and(|d| Some(d.revision.0) == review.revision),
            "rules changed during gate"
        );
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
