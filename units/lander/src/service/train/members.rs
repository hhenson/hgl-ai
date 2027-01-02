use super::*;

impl Train {
    pub(in super::super) fn dispatches(&self) -> bool {
        self.dispatch
    }

    pub(in super::super) fn can_judge_later(&self) -> bool {
        !self.passed && !self.again
    }

    pub(in super::super) fn start_formation(&mut self) {
        self.members.clear();
        self.paths.clear();
        self.member_paths.clear();
        self.planned.clear();
        self.targets.clear();
        self.active = 0;
    }

    pub(in super::super) fn live(batch: Batch) -> Self {
        Self {
            live: Some(batch),
            gate: true,
            dispatch: true,
            ..Self::default()
        }
    }

    pub(super) fn admit(
        &mut self,
        ask: &LandAsk,
        visit: String,
        judged: &mut Judged,
    ) -> Result<Admission> {
        let staged = judged.staged.take().context("missing train merge")?;
        let paths = judged.change.take().context("missing member paths")?.paths;
        let overlaps = self
            .members
            .iter()
            .zip(&self.paths)
            .filter(|(_, other)| !other.is_disjoint(&paths))
            .map(|(m, _)| m.staged.pr)
            .collect();
        let mut targets = Vec::new();
        if let Some(member) = judged.member_paths.take() {
            self.member_paths.push(member);
            // Without units the gate itself names the platforms.
            if !plan::whole(&judged.rows) {
                targets.clone_from(&judged.targets);
            }
        }
        self.paths.push(paths);
        let member = Admission {
            request: ask.request.clone(),
            visit,
            after: judged.after,
            moved: judged.moved,
            staged,
            overlaps,
            targets,
            recipe_wait: None,
        };
        self.members.push(member.clone());
        Ok(member)
    }

    /// Judge against the previous merge. Every fetch and ref check must
    /// still see the same published main.
    pub(in super::super) async fn stage(
        &self,
        ws: &GitWorkspace,
        main: &str,
        ask: &LandAsk,
        cache: Option<&mut Merges>,
    ) -> Result<Staged> {
        if let Some(first) = self.members.first() {
            ensure!(
                first.staged.main == main,
                "main moved during train formation"
            );
        }
        let pr = ask.pr;
        let head = &ask.head;
        let parent = self.members.last().map_or(main, |m| &m.staged.merge);
        if let Some(staged) = cache.as_ref().and_then(|m| m.staged.as_ref())
            && staged.main == parent
            && staged.pr == pr
        {
            return Ok(staged.clone());
        }
        if ws.is_ancestor(head, parent).await? {
            if parent == main || ws.is_ancestor(head, main).await? {
                return Err(gone("BLOCKED", "already on main"));
            }
            return Err(PrefixConflict::Included.into());
        }
        let tree = match &cache {
            Some(m) if parent == main => Some(m.tree.clone()),
            _ => ws.batch_tree(parent, head).await?,
        };
        let Some(tree) = tree else {
            // Only a conflict needs to replay the prefixes. A conflict on
            // main itself must never be charged to the first member.
            if !self.members.is_empty()
                && (cache.is_some() || ws.batch_tree(main, head).await?.is_some())
            {
                for member in &self.members {
                    if ws.batch_tree(&member.staged.merge, head).await?.is_none() {
                        return Err(PrefixConflict::Merge(BlockingMember {
                            pr: member.staged.pr,
                            head: member.staged.head.clone(),
                            request: member.request.clone(),
                        })
                        .into());
                    }
                }
            }
            return Err(gone("CONFLICT", "the head conflicts with main"));
        };
        // Rebuilding the same prefix after a restart gives the same commit.
        let message = format!("Batch: merge #{pr} at {head}\n");
        let merge = ws
            .commit_tree(
                &tree,
                &[parent, head],
                &message,
                &lander_identity(),
                Time::UNIX_EPOCH,
            )
            .await?;
        let staged = Staged {
            pr,
            main: parent.to_owned(),
            head: head.clone(),
            tree,
            merge,
        };
        if let Some(cache) = cache {
            cache.staged = Some(staged.clone());
        }
        Ok(staged)
    }

    /// Keep saved sends and report a hold if the next group exceeds the budget.
    pub(super) fn affordable(
        &mut self,
        active: &TrainGate,
        spent: &Cost<'_>,
        (cost, most): (usize, u32),
        pending: Vec<Draft>,
        running: bool,
    ) -> Vec<Draft> {
        // One that was saved is counted and goes on, whatever becomes of the rest: it can still
        // show who is at fault.
        let (mut requests, fresh): (Vec<_>, Vec<_>) =
            pending.into_iter().partition(|job| spent.saved(job));
        let more = spent.more(&fresh);
        if more == 0 || cost + more <= most as usize {
            requests.extend(fresh);
        } else {
            // Their wait is over, so nothing else names them.
            if active.search.is_none() && self.refused.is_none() && !spent.charged {
                let name = |job: &Draft| {
                    let platform = crate::builds::platform(&job.body);
                    match job.body["unit"].as_str().filter(|_| active.unit_train()) {
                        Some(unit) => format!("{unit} {platform}: not run"),
                        None => format!("{platform}: not run"),
                    }
                };
                self.refused = Some(fresh.iter().map(name).collect::<Vec<_>>().join("; "));
            }
            match requests.is_empty() && !running {
                true => self.hold(active, (cost, more), most),
                false => self.wait_past(active, (cost, more), most),
            }
        }
        requests
    }

    /// What the next step takes, `more`, does not fit.
    pub(super) fn past(
        &mut self,
        gate: &TrainGate,
        (cost, more): (usize, usize),
        most: u32,
        command: &str,
    ) -> String {
        let searched = gate.search.as_ref().map(|s| s.failure.to_string());
        // Neither is there where a member went back and the rest is to be built.
        let rest = || "The rest of a red train has no gate yet".to_owned();
        let why = self.refused.take().or(searched).unwrap_or_else(rest);
        let main = &gate.members[0].staged.main[..12];
        format!(
            "{cost} extra builds on main {main}, the next step takes {more} more, and \
             figures.red_builds is {most}. {command}{why}"
        )
    }

    /// The work under way can still end this without a person.
    pub(super) fn wait_past(&mut self, gate: &TrainGate, builds: (usize, usize), most: u32) {
        let why = self.past(gate, builds, most, "");
        self.isolating = Some(format!("waiting for the work under way: {why}"));
    }

    /// Wait for a person, with the reason on line 5 and in the health check.
    pub(super) fn hold(&mut self, gate: &TrainGate, builds: (usize, usize), most: u32) {
        let held = Held::new(builds.0, builds.1, most);
        // Before the reason, because a long line loses its end.
        let command = format!("To go on: {}. ", held.command);
        let why = self.past(gate, builds, most, &command);
        self.held = Some(held);
        let then = "Drop the member at fault or raise the figure. If more than one change went \
                    back, look at main and at the builder first";
        self.stop(&why, then);
    }

    pub(super) fn stop(&mut self, why: &str, then: &str) {
        let why = format!("the train waits for a person: {why}");
        self.alarm = Some(format!("{why}. {then}"));
        self.isolating = Some(why);
    }

    /// Take the saved reasons as they are now. The pass for the pinned gate can have left
    /// one here that the pass for the later asks has ended.
    pub(super) fn see_passed_over<'a>(
        &mut self,
        asks: impl Iterator<Item = &'a LandAsk>,
        saved: &BTreeMap<String, String>,
    ) {
        self.passed_over = asks
            .filter_map(|ask| Some((ask.pr, saved.get(&ask.request)?.clone())))
            .collect();
    }

    /// Why the gate of before is still there.
    fn drains(&self) -> Option<String> {
        let old = self.draining.as_ref()?;
        Some(match self.rereads.is_empty() {
            true => format!("waiting for the earlier gate on {old} to finish"),
            false => format!("the gate on {old} stays while the forge reads labels again"),
        })
    }

    pub(super) fn describe(&self, pr: u64, judged: &mut Judged) {
        let standing = &mut judged.standing;
        let Some(index) = self.members.iter().position(|m| m.staged.pr == pr) else {
            let reason = match &judged.staged {
                Some(m) => format!("waiting to join the train on {}", m.main),
                None => "waiting to join the train".to_owned(),
            };
            standing.take::<()>(9, Err(on(9, reason)));
            // The one whose labels are unread is no member of this look.
            if self.rereads.contains(&pr)
                && let Some(why) = self.drains()
            {
                standing.replace(5, on(5, why));
            }
            return;
        };
        if index < self.active && !self.targets.is_empty() {
            judged.targets.clone_from(&self.targets);
        }
        let member = &self.members[index].staged;
        let (name, start, end) = if self.active == 0 {
            ("train", 0, self.members.len())
        } else if index < self.active {
            ("train", 0, self.active)
        } else {
            ("next train", self.active, self.members.len())
        };
        let tip = &self.members[end - 1].staged.merge;
        let mut waits = if let Some(why) = self.drains() {
            Some(why)
        } else if let Some(why) = &self.isolating {
            Some(why.clone())
        } else if self.active > 0 && standing.needs(5) {
            let why = if index >= self.active {
                "waiting for the preceding train to land"
            } else if self.passed && self.dispatch {
                "train gate passed, retrying the landing"
            } else if self.passed {
                "train gate passed, landing disabled in preview"
            } else {
                "waiting for the train gate"
            };
            let refused = self.refused.iter().filter(|_| index < self.active);
            Some(refused.fold(why.to_owned(), |why, refused| format!("{why}: {refused}")))
        } else {
            None
        };
        // First, because a long line loses its end.
        if index >= self.active
            && let Some(over) = self.passed_over.get(&pr)
        {
            waits = waits.map(|why| format!("passed over: {over}. Now {why}"));
        }
        if let Some(why) = waits {
            standing.replace(5, on(5, why));
        }
        let mut line = format!("{name} member {} of {}", index + 1 - start, end - start);
        let note = self.notes.get(&pr);
        if note.is_none() {
            line += &format!(" on {}, tip {tip}", member.main);
        }
        if index < self.active {
            line += &format!(", refused attempts: {}", self.refusals);
        }
        if let Some(note) = note {
            line += &format!(", {note}, tip {tip}");
        }
        standing.take(9, Ok(()));
        standing.says(9, &line);
    }
}
