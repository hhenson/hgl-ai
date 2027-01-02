//! A gate on the exact staged prefix can cover all its members (#6734).
//! Rebuild as an atomic batch and compare the final tree before taking the mark.
use super::*;

impl Lander {
    pub(in crate::service) async fn land_stack(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        stack: IndividualStack<'_>,
        main: &str,
        tip: &Staged,
    ) -> Result<bool> {
        let mut train = Train::default();
        // The gate of the tip has passed, and it covers them all.
        lane.started = stack.asks.iter().map(|ask| ask.request.clone()).collect();
        let mut members = Vec::new();
        let mut candidates = Vec::new();
        for ask in stack.asks {
            self.keep_lease(&lane.repo, r, s).await?;
            self.same_evt().await?;
            // Rejudge on each proposed parent. Restore individual mode even
            // when the receiver or the evidence store cannot answer.
            lane.train = Some(train);
            let looked = Box::pin(self.look(lane, s, ask, None, None)).await;
            train = lane.train.take().expect("stack");
            let (Ok(answered), mut view, mut judged) = looked? else {
                return Ok(false);
            };
            if lane.unread
                || judged.main.as_deref() != Some(main)
                || !judged.stands
                || !judged.standing.only_gate_open()
                || judged.standing.end().is_some()
                || !self.fresh_decision(lane, ask, &mut view, &judged).await?
                || self
                    .set_aside_before(ask, &answered.visit, &view)
                    .await?
                    .is_some()
            {
                return Ok(false);
            }
            // An individual gate covers just one unit. A dependency on
            // another unit cannot replace that unit's own verdicts.
            let [target] = judged.targets.as_slice() else {
                return Ok(false);
            };
            let different = |first: &Admission| first.targets != judged.targets;
            if !plan::is_unit(&target.unit)
                || judged.is_library
                || members.first().is_some_and(different)
            {
                return Ok(false);
            }
            let unit = target.unit.clone();
            members.push(train.admit(ask, answered.visit.clone(), &mut judged)?);
            candidates.push(Candidate {
                alone: false,
                flow: None,
                ask,
                answered,
                view,
                unit,
                scope: judged.scope,
                rows: judged.rows,
            });
        }
        let gate = TrainGate {
            members,
            platforms: Vec::new(),
            search: None,
            restart: None,
            sent: None,
        };
        let last = candidates.last().context("empty stack")?;
        if gate.tip().tree != tip.tree || gate.tip().head != tip.head {
            return Ok(false);
        }
        // Batch commits have different messages from staged commits. Read
        // the proof against the original parent, with no earlier-main reuse.
        let remote = lane.remotes.as_ref().context("no Git remotes")?;
        let file = plan::tests_file(&lane.repo, &last.unit, tip);
        let Some(recipe) = remote.ws.texts(&[file]).await?.pop().flatten() else {
            return Ok(false);
        };
        let view = &last.view;
        let originals =
            complete_originals(&view.events, &view.passed).map_err(anyhow::Error::msg)?;
        let proof = plan::Gate {
            ask: last.ask,
            life: lane.lives.get(&last.ask.request).copied(),
            staged: tip,
            unit: &last.unit,
            test_recipe: plan::recipe_rev(recipe.as_bytes()),
            change: None,
            originals: &originals,
            after: gate.after(),
            visit: None,
            moved: gate.moved(),
            asked: &lane.asked,
            past: None,
            recorded: None,
        };
        let mut found = Vec::new();
        for platform in &gate.members[0].targets[0].platforms {
            let Ok(pair) = proof.train_pass(self.hub.as_ref(), platform, None).await? else {
                return Ok(false);
            };
            let built = originals.iter().find(|m| m.place.seq == pair.0.build);
            if built.is_none_or(|m| m.body["tree"] != tip.tree) {
                return Ok(false);
            }
            found.push((&last.unit, pair));
        }
        proof::distinct(&found)?;
        let passes = found.into_iter().map(|(_, (_, pass))| pass).collect();
        let work = TrainWork {
            gate,
            passes,
            stack: Some(stack.mirror_refs),
        };
        let mark = lane.mark.take().context("no stack mark")?;
        let land = self.land_train(s, r, remote, mark, work, &candidates, None);
        Box::pin(land).await?;
        Ok(true)
    }
}
