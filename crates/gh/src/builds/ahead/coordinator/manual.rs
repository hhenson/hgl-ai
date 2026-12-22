//! Manual gates borrow the coordinator's projection under its lease. Outside
//! the active queue only an ejected head or a lone draft asks on actual main.
use super::*;

impl Report {
    fn wait_for_refresh(mut self) -> Self {
        self.stopped = Some("waiting for the coordinator to refresh its queue".into());
        self.awaiting_refill = true;
        self
    }
}

impl Snapshot {
    fn order(&self, targets: &[Target], report: &mut Report) -> bool {
        let order: Vec<_> = self.targets.iter().map(|t| format!("#{}", t.pr)).collect();
        report.messages.push(format!(
            "Coordinator landing order: {}",
            if order.is_empty() {
                "(empty)".into()
            } else {
                order.join(" ")
            }
        ));
        let mut seen = BTreeSet::new();
        let mut remaining = self.targets.iter();
        for t in targets {
            if !seen.insert(t.pr) {
                report.stopped = Some(format!("#{} listed twice", t.pr));
                return false;
            }
            if self.targets.iter().any(|q| q.pr == t.pr) && !remaining.any(|q| q.pr == t.pr) {
                report.stopped = Some("requested order differs from the coordinator's".into());
                return false;
            }
        }
        true
    }

    async fn changed(
        &self,
        forge: &impl Forge,
        repo: &str,
        prefix: usize,
    ) -> Result<Option<String>> {
        for t in &self.targets[..prefix] {
            if let Some(reason) = current_head(forge, repo, t.pr, t.expected.as_deref(), false)
                .await?
                .prefix_block(repo, t.pr)
            {
                return Ok(Some(reason));
            }
        }
        Ok(None)
    }
}

impl Replacement<'_> {
    /// A landing can keep the dispatch and retry history on the original
    /// pair. Only the live gate may accept a pass for the tree.
    async fn refill_status(
        &self,
        pos: &Position,
        saved: &Snapshot,
        name: &str,
        trees: &LandingTrees,
    ) -> Result<VerdictState> {
        let want = pos.want(self.repo, name, self.recipe);
        let held = saved
            .positions
            .iter()
            .find(|p| p.pr == pos.pr && p.head == pos.head && p.tree == pos.tree)
            .filter(|p| {
                p.base == pos.base
                    || !verdict_platform(name)
                        .is_some_and(|platform| self.base_required.contains(&platform))
            })
            .unwrap_or(pos);
        let scoped = self.builds.ahead(&held.parts);
        let status = Requests::RefillStatus(&scoped);
        if held.base == pos.base {
            return Box::pin(verdict_for(self.bus, status, Some(trees), &want)).await;
        }
        let live = Box::pin(verdict_for(
            self.bus,
            Requests::InspectAhead,
            Some(trees),
            &want,
        ))
        .await?;
        if !matches!(live, VerdictState::Missing(_)) {
            return Ok(live);
        }
        let original = held.want(self.repo, name, self.recipe);
        match Box::pin(verdict_for(self.bus, status, None, &original)).await? {
            VerdictState::Pass(_) => Ok(VerdictState::Missing(Some(
                "retained pass does not verify this tree".into(),
            ))),
            other => Ok(other),
        }
    }

    pub(in crate::builds::ahead) async fn join(
        &self,
        forge: &impl Forge,
        s: &Settings,
        main: &str,
        targets: &[Target],
    ) -> Result<Report> {
        let (bus, repo) = (self.bus, self.repo);
        let (saved, _) = load(bus, repo).await?;
        let mut report = Report::default();
        // The coordinator's own choice, never this caller's `train` flag (hgl-ai#2463).
        let preference = Preference::for_gate(bus, repo, saved.train).await?;
        report.order.clone_from(&preference.prs);
        if !saved.matches_order(&preference) {
            report.messages.push(format!(
                "Landing order changed to {:?}. Waiting for a fresh projection \
                 (order revision {} saved {}, train revision {} saved {}).",
                preference.prs,
                preference.revision,
                saved.order_revision,
                preference.train_revision,
                saved.train_revision
            ));
            return Ok(report.wait_for_refresh());
        }
        if !saved.order(targets, &mut report) {
            return Ok(report);
        }
        if let Some(message) = divergence(&preference.prs, &saved.positions) {
            report.messages.push(message);
        }
        let (entry, revision) = bus.state_last(&format!("gate.ahead.{repo}")).await?;
        let record: Record = entry
            .map(|e| serde_json::from_str(&e.value))
            .transpose()
            .map_err(|_| invalid("unreadable build queue"))?
            .unwrap_or_default();
        // Replacement records the queue before it publishes jobs and only
        // then checkpoints the snapshot. Even the first snapshot can be absent.
        if record.coordinator && !record.targets.is_empty() && saved.queue_revision != revision {
            return Ok(report.wait_for_refresh());
        }
        let mut outside = Vec::new();
        let mut prefix = 0;
        let mut positions = Vec::new();
        let mut draft = false;
        for target in targets {
            let pr = target.pr;
            let head = match current_head(
                forge,
                repo,
                pr,
                target.expected.as_deref(),
                targets.len() == 1,
            )
            .await?
            {
                Head::Current {
                    head,
                    draft: is_draft,
                    ..
                } => {
                    draft = is_draft;
                    head
                }
                Head::Blocked(reason) => {
                    report.stopped = Some(reason);
                    return Ok(report);
                }
            };
            if preference.dropped(pr, &head) {
                report.stopped = Some(format!("#{pr} dropped from the train at this head"));
                return Ok(report);
            }
            if !draft
                && let Some(i) = saved
                    .targets
                    .iter()
                    .position(|t| t.pr == pr && t.expected.as_ref() == Some(&head))
            {
                let Some(pos) = saved
                    .live_positions
                    .get(i)
                    .or_else(|| saved.positions.get(i))
                    .filter(|p| p.pr == pr && p.head == head)
                else {
                    report.stopped = Some(format!("#{pr} waiting for a buildable queue prefix"));
                    return Ok(report);
                };
                prefix = i + 1;
                positions.push(pos.clone());
            } else {
                outside.push((pr, head));
            }
        }
        if prefix > 0 {
            let paths: Vec<_> = s
                .gate_rules(repo)
                .verdicts_skip_paths
                .iter()
                .map(ToString::to_string)
                .collect();
            if saved.main != main
                || saved.recipe != self.recipe
                || saved.names != self.names
                || saved.skip_paths != paths
                || saved.queue_revision != revision
            {
                return Ok(report.wait_for_refresh());
            }
            // A request for just a follower still depends on every predecessor.
            if let Some(reason) = saved.changed(forge, repo, prefix).await? {
                report.stopped = Some(reason);
                return Ok(report);
            }
        }
        let mut projection = None;
        if !outside.is_empty() {
            // Fetch once, without advancing the base between manual requests.
            let projection =
                projection.insert(fetch_projection(forge, s, repo, main, &outside).await?);
            let dir = projection.url()?;
            let reasons = Box::pin(Candidates::outside(
                forge,
                s,
                bus,
                repo,
                main,
                dir.as_ref(),
                &outside,
            ))
            .await?;
            let patterns = s.gate_rules(repo).verdicts_skip_paths;
            for (pr, head) in &outside {
                let Some(tree) = projection.landing_tree(head).await? else {
                    report.stopped = Some(format!("{repo} #{pr}: merge conflict on {main}"));
                    return Ok(report);
                };
                let ejected = saved
                    .failed
                    .get(pr)
                    .is_some_and(|f| f.head == *head && !f.readmitted);
                let why = if draft {
                    "draft"
                } else if ejected {
                    "ejected after gate failure"
                } else {
                    reasons[pr]
                };
                // Landing cars gate only on their stacked base (hgl-ai#2617).
                // Main alone serves readmission of an ejected head and a lone
                // draft, which can never join the stack.
                if !draft && !ejected {
                    report.messages.push(format!(
                        "#{pr} outside queue ({why}), not gated on main alone"
                    ));
                    report.stopped = Some(format!("#{pr} is not in the landing stack ({why})"));
                    return Ok(if reasons[pr] == WAITING_TO_JOIN {
                        report.wait_for_refresh()
                    } else {
                        report
                    });
                }
                let base_tree = projection.landing_tree(main).await.ok().flatten();
                // A release cut is gated on the nightly's steps whatever the exemption.
                let cut =
                    crate::gate::release::position_cut(bus, dir, repo, head, main, self.recipe)
                        .await?;
                positions.push(Position {
                    pr: *pr,
                    head: head.clone(),
                    base: main.into(),
                    tree,
                    base_tree,
                    parts: Vec::new(),
                    base_main: None,
                    ahead: Vec::new(),
                    states: Vec::new(),
                    skip: cut == crate::gate::release::Cut::No
                        && history::skips_paths(dir, main, head, &patterns).await?,
                    release: Some(cut),
                });
                report.messages.push(format!(
                    "#{pr} outside queue ({why}), checking on main alone"
                ));
            }
        }
        let mut active = Box::pin(self.admission_scan(forge, &record)).await?;
        let trees = LandingTrees::for_repo(s, repo, forge.git_read_token());
        let dir = projection.as_ref().map(Projection::url).transpose()?;
        active
            .recover_ready(&positions, dir.map(AsRef::as_ref), &trees)
            .await;
        // The job scan and outside fetch can outlive a predecessor's pin.
        if let Some(reason) = saved.changed(forge, repo, prefix).await? {
            report.stopped = Some(reason);
            return Ok(report);
        }
        for (pr, head) in &outside {
            report.stopped = match current_head(forge, repo, *pr, Some(head), draft).await? {
                Head::Blocked(reason) => Some(reason),
                Head::Current { draft: now, .. } if now != draft => {
                    Some(format!("{repo} #{pr}: draft status changed"))
                }
                Head::Current { .. } => continue,
            };
            return Ok(report);
        }
        confirm_main(forge, repo, main).await?;
        if Preference::for_gate(bus, repo, saved.train).await? != preference {
            report
                .messages
                .push("Landing order changed during manual gate".into());
            return Ok(report.wait_for_refresh());
        }
        positions.sort_by_key(|pos| targets.iter().position(|t| t.pr == pos.pr));
        report.positions = positions;
        for pos in report.positions.iter_mut().filter(|p| !p.skip) {
            // The first clean candidate has a saved position before dispatch
            // starts. A lone survivor of an active queue stays coordinator-owned.
            let manual =
                pos.base == main && (!saved.active || outside.iter().any(|(pr, _)| *pr == pos.pr));
            let trees = pos.trees();
            for name in &self.names {
                let want = Want {
                    forge: Some(forge),
                    ..pos.want(repo, name, self.recipe)
                };
                let state = if let Some((_, id)) = verdict_platform(name)
                    .and_then(|platform| active.matching(&want, platform, &pos.tree))
                {
                    match Box::pin(verdict_for(bus, Requests::InspectAhead, None, &want)).await? {
                        judged @ (VerdictState::Pass(_) | VerdictState::Fail(_)) => {
                            pos.judge(judged)
                        }
                        _ => VerdictState::Building(id.into()),
                    }
                } else if manual {
                    let request = Requests::Manual(self.builds, self.lock, &pos.tree);
                    Box::pin(verdict_for(bus, request, Some(&trees), &want)).await?
                } else {
                    Box::pin(self.refill_status(pos, &saved, name, &trees)).await?
                };
                if !manual && matches!(state, VerdictState::Missing(None)) {
                    report.awaiting_refill = true;
                }
                pos.states.push((name.clone(), state));
            }
        }
        Ok(report)
    }
}
