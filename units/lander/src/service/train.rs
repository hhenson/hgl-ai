//! Form a train, send its gate and land it. A repository with units has one gate for the
//! units of all members, and a decision of its own (`landing-attempt.v4`,
//! or v7 where scoped marks are written).
use super::*;
use crate::journal::{Admission, Cost, MemberCheck, TrainGate, TrainJobs, TrainWork};

pub(super) mod ahead;
mod aside;
pub(super) mod capacity;
mod formation;
mod isolate;
mod passed;
mod proof;
mod review;
mod solo;
use formation::{Tip, UnitPair};
use proof::Proof;

enum Progress {
    Waiting,
    Narrow(Probe),
    Passed(Box<TrainWork>),
}

pub(super) enum Formation<'a> {
    All,
    Pinned(&'a TrainGate),
    Later,
}
use crate::landing::lander_identity;

#[derive(Debug)]
pub(super) enum PrefixConflict {
    Included,
    Merge(u64),
}

impl std::fmt::Display for PrefixConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Included => f.write_str("head already included in the train"),
            Self::Merge(pr) => write!(f, "conflicts with #{pr} in the train"),
        }
    }
}

impl std::error::Error for PrefixConflict {}

#[derive(Default)]
struct Probe {
    failures: Vec<plan::TrainFailure>,
    passes: Vec<crate::builds::DispatchPass>,
}

/// Only immutable Git results survive a look. Keep at most one prefix per ask.
pub(super) struct Merges {
    main: String,
    head: String,
    tree: String,
    staged: Option<Staged>,
    paths: Option<BTreeSet<String>>,
}

impl Merges {
    pub(super) fn matches(&self, main: &str, ask: &LandAsk) -> bool {
        self.main == main && self.head == ask.head
    }
}

#[derive(Default)]
pub(super) struct Train {
    live: Option<Batch>,
    pub(super) compiling: bool,
    notes: BTreeMap<u64, String>,
    /// Why an earlier formation left out a member of the next train.
    passed_over: BTreeMap<u64, String>,
    failed_compile: Option<(usize, plan::TrainFailure)>,
    members: Vec<Staged>,
    paths: Vec<BTreeSet<String>>,
    member_paths: Vec<crate::tier::MemberPaths>,
    plan_only: bool,
    planned: Vec<UnitPair>,
    targets: Vec<GateUnit>,
    /// Of each unit and platform of `targets`, once all of them passed.
    proofs: Vec<crate::builds::DispatchPass>,
    gate: bool,
    dispatch: bool,
    active: usize,
    refusals: u64,
    pub(super) passed: bool,
    pub(super) again: bool,
    draining: Option<String>,
    isolating: Option<String>,
    /// Why the train waits for a person, for the health check.
    pub(super) alarm: Option<String>,
    /// What the gate waits for, where that is more than running work.
    refused: Option<String>,
}

impl Train {
    pub(super) fn dispatches(&self) -> bool {
        self.dispatch
    }

    pub(super) fn can_judge_later(&self) -> bool {
        !self.passed && !self.again
    }

    pub(super) fn start_formation(&mut self) {
        self.members.clear();
        self.paths.clear();
        self.member_paths.clear();
        self.planned.clear();
        self.targets.clear();
        self.active = 0;
    }

    pub(super) fn live(batch: Batch) -> Self {
        Self {
            live: Some(batch),
            gate: true,
            dispatch: true,
            ..Self::default()
        }
    }

    fn admit(&mut self, ask: &LandAsk, visit: String, judged: &mut Judged) -> Result<Admission> {
        let staged = judged.staged.take().context("missing train merge")?;
        let paths = judged.change.take().context("missing member paths")?.paths;
        let overlaps = self
            .members
            .iter()
            .zip(&self.paths)
            .filter(|(_, other)| !other.is_disjoint(&paths))
            .map(|(m, _)| m.pr)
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
        self.members.push(staged.clone());
        Ok(Admission {
            request: ask.request.clone(),
            visit,
            after: judged.after,
            moved: judged.moved,
            staged,
            overlaps,
            targets,
            recipe_wait: None,
        })
    }

    /// Judge against the previous merge. Every fetch and ref check must
    /// still see the same published main.
    pub(super) async fn stage(
        &self,
        ws: &GitWorkspace,
        main: &str,
        ask: &LandAsk,
        cache: Option<&mut Merges>,
    ) -> Result<Staged> {
        if let Some(first) = self.members.first() {
            ensure!(first.main == main, "main moved during train formation");
        }
        let pr = ask.pr;
        let head = &ask.head;
        let parent = self.members.last().map_or(main, |m| &m.merge);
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
                    if ws.batch_tree(&member.merge, head).await?.is_none() {
                        return Err(PrefixConflict::Merge(member.pr).into());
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
    fn affordable(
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
    fn past(&mut self, gate: &TrainGate, (cost, more): (usize, usize), most: u32) -> String {
        let searched = gate.search.as_ref().map(|s| s.failure.to_string());
        // Neither is there where a member went back and the rest is to be built.
        let rest = || "The rest of a red train has no gate yet".to_owned();
        let why = self.refused.take().or(searched).unwrap_or_else(rest);
        let main = &gate.members[0].staged.main[..12];
        format!(
            "{cost} extra builds on main {main}, the next step takes {more} more, and \
             figures.red_builds is {most}. {why}"
        )
    }

    /// The work under way can still end this without a person.
    fn wait_past(&mut self, gate: &TrainGate, builds: (usize, usize), most: u32) {
        let why = self.past(gate, builds, most);
        self.isolating = Some(format!("waiting for the work under way: {why}"));
    }

    /// Wait for a person, with the reason on line 5 and in the health check.
    fn hold(&mut self, gate: &TrainGate, builds: (usize, usize), most: u32) {
        let why = self.past(gate, builds, most);
        let then = "Drop the member at fault or raise the figure. If more than one change went \
                    back, look at main and at the builder first";
        self.stop(&why, then);
    }

    fn stop(&mut self, why: &str, then: &str) {
        let why = format!("the train waits for a person: {why}");
        self.alarm = Some(format!("{why}. {then}"));
        self.isolating = Some(why);
    }

    /// Take the saved reasons as they are now. The pass for the pinned gate can have left
    /// one here that the pass for the later asks has ended.
    fn see_passed_over<'a>(
        &mut self,
        asks: impl Iterator<Item = &'a LandAsk>,
        saved: &BTreeMap<String, String>,
    ) {
        self.passed_over = asks
            .filter_map(|ask| Some((ask.pr, saved.get(&ask.request)?.clone())))
            .collect();
    }

    fn describe(&self, pr: u64, judged: &mut Judged) {
        let standing = &mut judged.standing;
        let Some(index) = self.members.iter().position(|m| m.pr == pr) else {
            let reason = match &judged.staged {
                Some(m) => format!("waiting to join the train on {}", m.main),
                None => "waiting to join the train".to_owned(),
            };
            standing.take::<()>(9, Err(on(9, reason)));
            return;
        };
        if index < self.active && !self.targets.is_empty() {
            judged.targets.clone_from(&self.targets);
        }
        let member = &self.members[index];
        let (name, start, end) = if self.active == 0 {
            ("train", 0, self.members.len())
        } else if index < self.active {
            ("train", 0, self.active)
        } else {
            ("next train", self.active, self.members.len())
        };
        let tip = &self.members[end - 1].merge;
        let mut waits = if let Some(old) = &self.draining {
            Some(format!("waiting for the earlier gate on {old} to finish"))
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

impl Lander {
    /// Check published main independently of the proposed prefix, before even
    /// the visit sweep asks the receiver. Remove only entries we settled here.
    pub(super) async fn check_main(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        asks: &mut Vec<(LandAsk, (usize, usize))>,
        conflicts: &mut BTreeSet<u64>,
        scope: impl Fn(u64) -> bool,
    ) -> Result<()> {
        let mut removed = BTreeSet::new();
        if !asks.iter().any(|(a, _)| scope(a.pr)) {
            return Ok(());
        }
        let remote = lane.remotes.as_ref().context("no Git remotes")?;
        let main = &remote
            .ws
            .remote_ref(&remote.forge, MAIN)
            .await?
            .context("main is absent")?;
        // A landing changes the base for everyone, but the workspace usually
        // has the new main and the waiting heads already. Fetch only missing
        // histories. The live refs are checked before refusal or admission.
        if !remote.ws.commit_exists(main).await? {
            let fetched = remote
                .ws
                .fetch_ref_history(&remote.forge, MAIN, "refs/hgl/main")
                .await?;
            ensure!(
                fetched.as_ref() == Some(main),
                "main moved during train formation"
            );
        }
        for (ask, place) in asks.iter().filter(|(a, _)| scope(a.pr)) {
            if main == &ask.head
                || lane
                    .merges
                    .get(&ask.request)
                    .is_some_and(|m| m.matches(main, ask))
            {
                continue;
            }
            self.keep_lease(&lane.repo, r, s).await?;
            let remote = lane.remotes.as_ref().context("no Git remotes")?;
            let ws = &remote.ws;
            let pull = pull_ref(ask.pr);
            let probe = async {
                if !ws.commit_exists(&ask.head).await? {
                    let fetched = ws
                        .fetch_ref_history(&remote.forge, &pull, "refs/hgl/head")
                        .await?;
                    ensure!(
                        fetched.as_ref() == Some(&ask.head),
                        "head moved during train formation"
                    );
                }
                ws.batch_tree(main, &ask.head).await
            }
            .await;
            if let Ok(Some(tree)) = probe {
                lane.merges.insert(
                    ask.request.clone(),
                    Merges {
                        main: main.clone(),
                        head: ask.head.clone(),
                        tree,
                        staged: None,
                        paths: None,
                    },
                );
                continue;
            }

            if ws.remote_ref(&remote.forge, &pull).await?.as_ref() != Some(&ask.head) {
                // Even a locally present object can be unrelated to this pull.
                // Let the usual judgement give a moved head its own reason.
                continue;
            }
            probe?;
            self.same_evt().await?;
            let (issues, _) =
                risk::issues(self.hub.as_ref(), &ask.repo, &s.full(&ask.repo), ask.pr).await?;
            // Merge conflict reporting does not judge visit-bound evidence.
            let (mut view, task) = self.read_change(lane, s, ask, issues, false).await?;
            ensure!(!lane.unread, "incomplete train history");
            let mut judged = Judged {
                batch: Some(lane.batch),
                main: Some(main.clone()),
                fetched: true,
                ..Default::default()
            };
            if let Some(reason) = over(ask, &view, task) {
                judged.standing.take::<()>(1, Err(reason));
            } else {
                judged
                    .standing
                    .take::<()>(6, Err(gone("CONFLICT", "the head conflicts with main")));
            }
            let (end, why) = judged.standing.end().context("missing conflict decision")?;
            let mut wait = self.unsure(lane, ask, &judged).await?;
            if wait.is_none() {
                self.tell(ask, &judged.status(ask, *place)?).await?;
                ensure!(
                    !view.extend(self.hub.as_ref(), self.newest().await?).await?,
                    "news during conflict decision"
                );
                wait = self.unsure(lane, ask, &judged).await?;
            }
            if let Some(reason) = wait {
                ensure!(!lane.unread, "incomplete train history");
                lane.main_wait
                    .insert(ask.request.clone(), (main.clone(), reason));
                conflicts.insert(ask.pr);
                continue;
            }
            let remote = lane.remotes.as_ref().context("no Git remotes")?;
            ensure!(
                remote.ws.remote_ref(&remote.forge, MAIN).await?.as_ref() == Some(main)
                    && remote.ws.remote_ref(&remote.forge, &pull).await?.as_ref()
                        == Some(&ask.head),
                "head or main moved"
            );
            if lane.train.as_ref().is_none_or(|train| train.live.is_some()) {
                self.check_train_enabled(&lane.repo, lane.batch)?;
            }
            self.terminal(r, s, ask, &judged, end, &why).await?;
            conflicts.insert(ask.pr);
            removed.insert(ask.request.clone());
        }
        if !removed.is_empty() {
            asks.retain(|(a, _)| !removed.contains(&a.request));
            // Keep the original snapshot for the queue guard, minus our own removals.
            let total = asks.len();
            for (index, (_, place)) in asks.iter_mut().enumerate() {
                *place = (index + 1, total);
            }
        }
        Ok(())
    }

    pub(super) async fn hold_train(
        &self,
        lane: &mut Lane,
        asks: &[(LandAsk, (usize, usize))],
        why: &str,
    ) -> Result<()> {
        for (ask, place) in asks {
            let mut judged = Judged {
                batch: Some(lane.batch),
                ..Judged::default()
            };
            judged.standing.word = lane.words.get(&ask.request).cloned();
            judged.standing.gone = true;
            judged.standing.replace(5, on(5, why));
            judged.standing.replace(9, on(9, "waiting to form a train"));
            let body = judged.status(ask, *place)?;
            if lane.told.get(&ask.request) != Some(&body) {
                self.tell(ask, &body).await?;
                lane.told.insert(ask.request.clone(), body);
            }
        }
        Ok(())
    }

    /// Settle saved pushes before this point. Do not start a retry, a probe
    /// or another push while the operator takes the repository out of service.
    pub(super) async fn drain_train(&self, j: &mut Journal, repo: &str) -> Result<bool> {
        self.clean_ahead(j, &self.settings.current().figures, true)
            .await?;
        let Some(gate) = j.train_gate().cloned() else {
            capacity::release(self.hub.as_ref(), j, repo).await?;
            return Ok(false);
        };
        ensure!(!j.outstanding(), "a train push still needs settlement");
        if self
            .cancellations
            .train_ended(
                self.hub.as_ref(),
                repo,
                &gate,
                j.train_jobs(),
                j.train_answers(),
                None,
            )
            .await?
            .is_none()
        {
            return Ok(false);
        }
        self.mend_answers(j, repo, &gate).await?;
        j.save_train(Vec::new(), None, Default::default()).await?;
        capacity::release(self.hub.as_ref(), j, repo).await?;
        Ok(true)
    }

    /// [Self::drain_train] of a repository that is not served any more.
    pub(super) async fn drain_followed(
        &self,
        slot: &mut Slot,
        repo: &str,
        figures: &Figures,
    ) -> Result<bool> {
        if !Journal::needs_drain(self.hub.as_ref(), repo).await? {
            return Ok(false);
        }
        if slot.journal.is_none() {
            let ttl = seconds(figures.lease_seconds);
            Journal::mend_train(self.hub.clone(), repo, &self.holder, ttl, &self.mended).await?;
        }
        let j = self.journal(slot, repo, figures).await?;
        self.drain_train(j, repo).await
    }

    /// Run one look in an isolated workspace without dispatch.
    #[cfg(feature = "integration")]
    pub async fn preview_train(&self, repo: &str) -> Result<Vec<Staged>> {
        Ok(self.preview(repo, Train::default()).await?.members)
    }

    /// Exercise the real gate against scripted peers. No main update.
    #[cfg(feature = "integration")]
    pub async fn preview_train_gate(&self, repo: &str) -> Result<(Vec<Staged>, bool)> {
        let train = self
            .preview(
                repo,
                Train {
                    gate: true,
                    ..Train::default()
                },
            )
            .await?;
        Ok((train.members, train.passed))
    }

    /// The test revision and initial request of every pair. Sends no gate and lands no
    /// train. It is a whole look all the same: it can move the mark and the ahead fence,
    /// save the journal and publish statuses, so give it isolated peers.
    #[cfg(feature = "integration")]
    pub async fn preview_unit_plan(&self, repo: &str) -> Result<Vec<(u64, Draft)>> {
        Ok(self
            .preview(
                repo,
                Train {
                    gate: true,
                    plan_only: true,
                    ..Train::default()
                },
            )
            .await?
            .planned
            .into_iter()
            .map(|pair| (pair.revision, pair.draft))
            .collect())
    }

    /// The EVT places of the build and the verdict of each pair, once the whole unit gate
    /// passed. It writes what [Self::preview_unit_plan] does.
    #[cfg(feature = "integration")]
    pub async fn preview_unit_proof(&self, repo: &str) -> Result<Option<Vec<(u64, u64)>>> {
        let train = Train {
            gate: true,
            plan_only: true,
            ..Train::default()
        };
        let train = self.preview(repo, train).await?;
        let places = train.proofs.iter().map(|p| (p.build, p.verdict)).collect();
        Ok(train.passed.then_some(places))
    }

    #[cfg(feature = "integration")]
    pub async fn exercise_train(&self, repo: &str) -> Result<bool> {
        Ok(self
            .preview(
                repo,
                Train {
                    gate: true,
                    dispatch: true,
                    ..Train::default()
                },
            )
            .await?
            .passed)
    }

    #[cfg(feature = "integration")]
    async fn preview(&self, repo: &str, train: Train) -> Result<Train> {
        let mut lane = Lane::new(repo.to_owned());
        lane.train = Some(train);
        let (again, trouble) = self.round(&mut lane).await?;
        ensure!(
            !again && trouble.is_none(),
            "train needs another look: {trouble:?}"
        );
        Ok(lane.train.expect("preview"))
    }

    pub(super) async fn form_train(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        asks: &[(LandAsk, (usize, usize))],
        refused_visits: &BTreeSet<u64>,
        formation: Formation<'_>,
    ) -> Result<()> {
        let (
            lease,
            order,
            active,
            jobs,
            mut answers,
            recheck,
            mut reviews,
            build_ids,
            saved_positions,
        ) = {
            let mut slot = r.slot.lock().await;
            let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
            (
                journal.lease_token().to_owned(),
                journal.train().to_vec(),
                journal.train_gate().cloned(),
                journal.train_jobs().clone(),
                journal.train_answers().clone(),
                journal.train_wait().cloned(),
                journal.review_wait().clone(),
                journal
                    .ahead()
                    .rows
                    .iter()
                    .flat_map(|p| p.jobs.iter().map(|j| j.build().to_owned()))
                    .collect::<BTreeSet<_>>(),
                journal
                    .ahead()
                    .rows
                    .iter()
                    .take_while(|p| !p.jobs.is_empty())
                    .map(|p| p.member.clone())
                    .collect::<Vec<_>>(),
            )
        };
        let pinned_first = if let Formation::Pinned(first) = formation {
            ensure!(active.as_ref() == Some(first), "train gate changed");
            true
        } else {
            false
        };
        let cfg = s.compile_ahead.get(&lane.repo).copied().filter(|_| {
            jobs.is_empty()
                && active.as_ref().is_none_or(|g| g.search.is_none())
                && lane.train.as_ref().is_some_and(|t| t.live.is_some())
        });
        lane.train.as_mut().expect("train").compiling = cfg.is_some();
        let mut compiled_events = BTreeMap::new();
        let mut following: Vec<Candidate<'_>> = Vec::new();
        // Flow destinations must check the entire queue for ancestors before
        // dispatch. That full pass already has the successor's visits.
        let full_flow = lane.flow_destination && matches!(formation, Formation::All);
        let mut unchanged = true;
        let mut successor = Train::default();
        let mut plans = Vec::new();
        let mut can_test_prefix = true;
        let mut candidates: Vec<Candidate<'_>> = Vec::new();
        let pinned = active
            .iter()
            .flat_map(|g| g.members.iter())
            .map(|m| &m.request)
            .collect::<BTreeSet<_>>();
        // Preserve first admission through restarts. Queue order breaks
        // ties between changes first found ready in this look.
        let places: BTreeMap<_, _> = active
            .iter()
            .flat_map(|g| g.members.iter())
            .chain(order.iter().filter(|m| !pinned.contains(&m.request)))
            .map(|m| &m.request)
            .zip(0..)
            .collect();
        let mut ordered: Vec<_> = asks.iter().collect();
        ordered.sort_by_key(|(ask, _)| places.get(&ask.request).copied().unwrap_or(usize::MAX));
        reviews.retain(|id| asks.iter().any(|(a, _)| a.request == id));
        let queued: Vec<_> = ordered.iter().map(|(ask, _)| ask).collect();
        let expand = async |lane: &mut Lane, reviews: &mut crate::journal::ReviewWait| {
            let ws = &lane.remotes.as_ref().context("no Git remotes")?.ws;
            let repo = &lane.repo;
            let renew = async || self.keep_lease(repo, r, s).await;
            let mut scan = review::Scan::new(&mut lane.review_ancestry, &queued);
            let failures = scan
                .paths(&mut lane.merges, &renew, async |merge: &Merges| {
                    use crate::evidence::carry;
                    let (_, mut paths) = carry::comparison(ws, &merge.main, &merge.head).await?;
                    paths.extend(carry::files(ws, &merge.main, &merge.tree, false).await?);
                    Ok(paths)
                })
                .await?;
            reviews
                .extend(
                    &queued,
                    &order,
                    &lane.gates,
                    &mut scan,
                    renew,
                    async |a, b, known| {
                        if known {
                            ws.known_ancestor(a, b).await
                        } else {
                            ws.is_ancestor(a, b).await
                        }
                    },
                )
                .await?;
            Ok::<_, anyhow::Error>(failures)
        };
        let mut path_failures = if reviews.excluded.is_empty() {
            lane.review_ancestry.clear();
            BTreeMap::new()
        } else {
            expand(lane, &mut reviews).await?
        };
        let mut deferred = BTreeSet::new();
        let mut ready = Vec::new();
        let mut statuses = Vec::new();
        let limits = s.recipe_limits(&lane.repo);
        let mut solo: Option<solo::Solo<'_>> = None;
        let waiting: BTreeMap<_, _> = order
            .iter()
            .filter(|m| m.recipe_wait.is_some())
            .map(|m| (&m.request, m))
            .collect();
        for entry in ordered {
            let (ask, place) = entry;
            // Give the pinned gate its landing decision before judging another train.
            if pinned_first && !pinned.contains(&ask.request) {
                deferred.insert(ask.request.as_str());
                continue;
            }
            self.keep_lease(&lane.repo, r, s).await?;
            self.same_evt().await?;
            if let Some((main, why)) = lane.main_wait.get(&ask.request) {
                let mut judged = Judged {
                    batch: Some(lane.batch),
                    main: Some(main.clone()),
                    ..Default::default()
                };
                judged.standing.word = lane.words.get(&ask.request).cloned();
                judged.standing.take::<()>(1, Err(on(1, why)));
                statuses.push((ask, *place, judged));
                continue;
            }
            if refused_visits.contains(&ask.pr) {
                self.hold_train(
                    lane,
                    std::slice::from_ref(entry),
                    "receiver refused this pull request",
                )
                .await?;
                continue;
            }
            let saved_wait = waiting.get(&ask.request).copied();
            // A parked edit was judged on published main. Keep it out of
            // the pinned prefix and out of the parents of later admissions.
            let prefix = (active.is_some() && saved_wait.is_some())
                .then(|| lane.train.replace(Train::default()));
            let looked = self
                .look(lane, s, ask, path_failures.remove(&ask.request))
                .await;
            if let Some(prefix) = prefix {
                lane.train = prefix;
            }
            let (asked, mut view, mut judged) = looked?;
            // An earlier descendant can already contain this head. Staging
            // then stopped before the flow was known. Judge on published
            // main for exclusions, never to append that merge to the prefix.
            let check_conflict = lane.flow_destination && judged.prefix_conflict;
            let mut on_main = None;
            if check_conflict
                || (judged.standing.end().is_some()
                    && !ready.is_empty()
                    && !(cfg.is_some() && judged.prefix_conflict))
            {
                let prefix = lane.train.replace(Train::default());
                let standalone = self.look(lane, s, ask, None).await;
                lane.train = prefix;
                let (_, fresh, alone) = standalone?;
                ensure!(alone.main == judged.main, "train base changed");
                if check_conflict {
                    on_main = Some(alone.standing);
                } else if alone.standing.end().is_some() {
                    view = fresh;
                    judged = alone;
                } else {
                    let mut alone = alone;
                    alone
                        .standing
                        .replace(9, on(9, "waiting for the preceding train"));
                    statuses.push((ask, *place, alone));
                    continue;
                }
            }
            if let Some((end, why)) = judged.standing.end() {
                ensure!(!lane.unread, "incomplete train history");
                self.tell(ask, &judged.status(ask, *place)?).await?;
                if self.fresh_decision(lane, ask, &mut view, &judged).await? {
                    if let Some(batch) = lane.train.as_ref().expect("preview").live {
                        self.check_train_enabled(&lane.repo, batch)?;
                    }
                    self.terminal(r, s, ask, &judged, end, &why).await?;
                }
                lane.train.as_mut().expect("preview").again = true;
                return Ok(());
            }
            ensure!(!lane.unread, "train waits for the remaining merge events");
            // Without the row (for example while Forge risk is missing),
            // needs(5) is a default, not evidence that a gate will protect
            // this head. Keep its dependants out in either queue order.
            let root = on_main.as_ref().unwrap_or(&judged.standing);
            let waiting = (lane.flow_destination
                && root.flow.as_ref().is_none_or(|f| f.mark.is_none()))
                || (!root.needs(5) && !root.holds());
            let flow = judged.standing.flow.as_ref().filter(|f| f.mark.is_some());
            // A test waiver may have ended while this request was held.
            // Its own gate can now run even if a join-only proof is absent.
            let alone = flow.is_some()
                && !judged.standing.can_join()
                && ready.is_empty()
                && (judged.standing.holds() || judged.standing.only_gate_open());
            // A temporary hold ends as soon as ordinary admission is
            // possible. Only a timed-out green gate must await its review.
            let may_join = judged.standing.can_join()
                && (reviews.before_gate.contains(&ask.request)
                    || judged.standing.review_wait().is_none());
            if !waiting && (alone || may_join) {
                reviews.release(&ask.request);
            }
            // No gate starts a review timer here. Exclude a waiting root
            // immediately, together with every ask that could carry it.
            if waiting && reviews.hold_before_gate(&ask.request) {
                path_failures = expand(lane, &mut reviews).await?;
                // Admission order can differ from ancestry. Re-form before
                // sending any work if the closure reaches an earlier member.
                if ready
                    .iter()
                    .any(|m: &Admission| reviews.excluded.contains_key(&m.request))
                {
                    let mut slot = r.slot.lock().await;
                    let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
                    ensure!(
                        journal.lease_token() == lease
                            && journal.train() == order
                            && journal.train_gate() == active.as_ref(),
                        "train changed during exclusion"
                    );
                    journal.save_train(order, active, reviews).await?;
                    lane.train.as_mut().expect("preview").again = true;
                    return Ok(());
                }
            }
            if reviews.excluded.contains_key(&ask.request) {
                let why = if lane.flow_destination {
                    "waiting for landing proofs on this change or a predecessor"
                } else {
                    "waiting for review after the green train timed out"
                };
                judged.standing.replace(9, on(9, why));
                statuses.push((ask, *place, judged));
                continue;
            }
            let eligible = judged.stands && (judged.standing.join_gate() || alone);
            if !build_ids.is_empty() && cfg.is_some() && eligible {
                for event in
                    complete_originals(&view.events, &view.passed).map_err(anyhow::Error::msg)?
                {
                    if event.env.kind == "evt.builder.built"
                        && event.env.v == 3
                        && event
                            .env
                            .about
                            .as_ref()
                            .is_some_and(|a| a.pr == Some(ask.pr))
                        && let Some(id) = event.body["id"].as_str()
                        && build_ids.contains(id)
                    {
                        compiled_events.insert(id.to_owned(), event.clone());
                    }
                }
            }
            if let Some(parked) = &mut solo
                && !parked
                    .can_pass(
                        &lane.remotes.as_ref().context("no Git remotes")?.ws,
                        &lane.gates,
                        ask,
                        judged.change.as_ref(),
                        eligible,
                    )
                    .await?
            {
                let why = if judged
                    .change
                    .as_ref()
                    .is_some_and(|c| crate::builds::changes_recipe(&c.paths))
                {
                    "root recipe changes need separate gates"
                } else {
                    "waiting for a predecessor behind the root recipe change"
                };
                judged.standing.replace(9, on(9, why));
                statuses.push((ask, *place, judged));
                continue;
            }
            if eligible {
                let answered = asked.map_err(anyhow::Error::msg)?;
                let visit = answered.visit.clone();
                let waited = saved_wait
                    .filter(|m| m.visit == visit && m.staged.head == ask.head)
                    .and_then(|m| m.recipe_wait);
                let units = !plan::whole(&judged.rows);
                let plan_only = lane.train.as_ref().expect("preview").plan_only;
                // Also on a later main.
                if judged.standing.needs(5)
                    && !plan_only
                    && let Some(why) = self.set_aside_before(ask, &visit, &view).await?
                {
                    if self.fresh_decision(lane, ask, &mut view, &judged).await? {
                        if let Some(batch) = lane.train.as_ref().expect("preview").live {
                            self.check_train_enabled(&lane.repo, batch)?;
                        }
                        self.terminal(r, s, ask, &judged, isolate::FAILED, &why)
                            .await?;
                    }
                    lane.train.as_mut().expect("preview").again = true;
                    return Ok(());
                }
                let train = lane.train.as_mut().expect("preview");
                if active.is_some() && waited.is_some() {
                    let mut member = saved_wait.expect("saved wait").clone();
                    member.staged = judged.staged.take().context("missing train merge")?;
                    ready.push(member);
                    statuses.push((ask, *place, judged));
                    continue;
                }
                if let Some(first) = candidates.first() {
                    ensure!(first.rows == judged.rows, "train gate settings changed");
                }
                let saved = active.as_ref().map(|_| pinned.contains(&ask.request));
                let limit = ((lane.batch.fits(saved, candidates.len())
                    && (saved.is_some() || cfg.is_none_or(|c| candidates.len() < c.length)))
                    || (saved.is_none() && !units && train.live.is_none()))
                    && candidates.first().is_none_or(|c| !c.alone);
                if train.include(units, ready.len(), candidates.len(), limit)? {
                    let remote = lane.remotes.as_ref().context("no Git remotes")?;
                    let skip = !judged.standing.needs(5)
                        && !crate::flow::Flow::gate(
                            candidates
                                .iter()
                                .filter_map(|c| c.flow.as_ref())
                                .chain(flow),
                        );
                    // Isolation can probe any prefix, even one whose own
                    // members omitted testing. If a prefix has no usable
                    // plan, land it separately before admitting tested work.
                    if !skip && (!can_test_prefix || judged.targets[0].platforms.is_empty()) {
                        judged
                            .standing
                            .replace(9, on(9, "waiting for a separate landing before testing"));
                        statuses.push((ask, *place, judged));
                        continue;
                    }
                    let previous_root = candidates.iter().any(|c| c.unit == plan::REPOSITORY);
                    let plan =
                        if skip && (!can_test_prefix || judged.targets[0].platforms.is_empty()) {
                            can_test_prefix = false;
                            Tip::new(&judged, ask)
                        } else {
                            match train.plan(&remote.ws, &judged, ask, previous_root).await {
                                Err(_) if skip => {
                                    can_test_prefix = false;
                                    Tip::new(&judged, ask)
                                }
                                other => other,
                            }
                        };
                    match plan {
                        Ok(next) => {
                            lane.passed_over.remove(&ask.request);
                            let candidate =
                                Candidate::new(ask, answered, view, &judged, alone, flow);
                            let member = train.admit(ask, visit, &mut judged)?;
                            if !skip
                                && active.is_none()
                                && solo.is_none()
                                && ready.is_empty()
                                && asks.len() > limits.0
                                && waited.unwrap_or(0) < limits.1
                                && crate::builds::changes_recipe(&train.paths[0])
                            {
                                solo = Some(solo::Solo::hold(
                                    train,
                                    member,
                                    next,
                                    candidate,
                                    waited.unwrap_or(0),
                                    limits,
                                ));
                            } else {
                                plans.push(next);
                                candidates.push(candidate);
                                ready.push(member);
                            }
                        }
                        // Close the prefix at a trigger or recipe boundary. Keep
                        // this admission and every later one for the next gate.
                        Err(e) if units && e.is::<Unmet>() && !plans.is_empty() => {
                            ready.push(train.admit(ask, visit, &mut judged)?);
                        }
                        Err(e) if e.is::<Unmet>() => {
                            // The next look finds it behind the gate of the others.
                            lane.passed_over.insert(ask.request.clone(), e.to_string());
                            judged.standing.replace(5, e);
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    unchanged &= saved_positions.get(ready.len()).is_some_and(|p| {
                        p.request == ask.request
                            && p.visit == visit
                            && Some(&p.staged) == judged.staged.as_ref()
                            && (!units || p.targets == judged.targets)
                    });
                    if (full_flow || matches!(formation, Formation::Later))
                        && let Some(c) = cfg
                        && !candidates.is_empty()
                        && !judged.targets[0].platforms.is_empty()
                        && ready.len() == candidates.len() + successor.paths.len()
                        && (unchanged || successor.paths.len() < c.length.min(lane.batch.limit()))
                    {
                        let ws = &lane.remotes.as_ref().context("no Git remotes")?.ws;
                        let published = judged
                            .main
                            .replace(ready[candidates.len() - 1].staged.merge.clone());
                        let previous_root = following.iter().any(|c| c.unit == plan::REPOSITORY);
                        let next = successor.plan(ws, &judged, ask, previous_root).await;
                        judged.main = published;
                        match next {
                            Ok(tip) if tip.platforms == plans[0].platforms => {
                                lane.passed_over.remove(&ask.request);
                                following.push(Candidate::new(
                                    ask, answered, view, &judged, alone, flow,
                                ));
                                successor.paths.push(
                                    judged
                                        .change
                                        .as_ref()
                                        .context("missing successor paths")?
                                        .paths
                                        .clone(),
                                );
                                successor
                                    .member_paths
                                    .extend(judged.member_paths.iter().cloned());
                            }
                            Ok(_) => (),
                            // The next gate will go without it, as this look sees it.
                            Err(e) if e.is::<Unmet>() && !units => {
                                lane.passed_over.insert(ask.request.clone(), e.to_string());
                            }
                            Err(e) if e.is::<Unmet>() || !judged.standing.needs(5) => (),
                            Err(e) => return Err(e),
                        }
                    }
                    ready.push(train.admit(ask, visit, &mut judged)?);
                }
            } else if let Some(member) = &judged.staged
                && Some(&member.main) != judged.main.as_ref()
                && let Some(reason) = judged.standing.review_wait()
            {
                // Only a real gap on published main should solicit a review.
                // Line 9 explains why it could not join this prefix.
                let wait = format!("waiting to join the train on {}: {reason}", member.main);
                let prefix = lane.train.replace(Train::default());
                let standalone = self.look(lane, s, ask, None).await;
                lane.train = prefix;
                let (_, _, mut alone) = standalone?;
                ensure!(
                    !lane.unread && alone.main == judged.main,
                    "train base changed"
                );
                alone.standing.replace(9, on(9, wait));
                judged = alone;
            }
            judged.standing.word = lane.words.get(&ask.request).cloned();
            statuses.push((ask, *place, judged));
        }

        let train = lane.train.as_mut().expect("preview");
        let parked =
            solo.and_then(|edit| edit.select(train, &mut ready, &mut plans, &mut candidates));
        let later = matches!(formation, Formation::Later);
        let mut gate = plans.last().map(|plan| TrainGate {
            members: ready.iter().take(candidates.len()).cloned().collect(),
            platforms: plan.platforms.clone(),
            search: None,
            restart: None,
        });
        // Keep gate-free membership in memory only. A previous job must
        // drain before the queue can be dispatched without its gate.
        let untested = gate_free(&candidates);
        // A later tested member can require a gate for a waived prefix.
        // Decide only after collecting the compatible group in queue order.
        let successor_len = if gate_free(&following) {
            0
        } else {
            following.len()
        };
        let waived = untested
            && candidates
                .iter()
                .any(|c| c.flow.as_ref().is_some_and(crate::flow::Flow::test_waived));
        for (ask, _, judged) in &mut statuses {
            if candidates.iter().any(|c| c.ask.request == ask.request)
                && let Some(flow) = &mut judged.standing.flow
            {
                flow.describe_testing(!untested, waived);
            }
        }
        let without_gate = if untested { gate.take() } else { None };
        // Rejudge the entire group. Any changed visit, parent, plan or
        // member discards the search once the running work has finished.
        if let (Some(old), Some(next)) = (&active, &mut gate)
            && old.members == next.members
            && old.platforms == next.platforms
        {
            next.restart = old.restart.clone();
            if let Some(search) = &old.search {
                if search.current(self.hub.as_ref()).await? {
                    next.search = Some(search.clone());
                    if !later {
                        train.isolating = Some(format!(
                            "isolating {}: testing the first {} of {} members",
                            search.failure,
                            old.width(),
                            old.members.len()
                        ));
                    }
                } else {
                    next.restart();
                }
            }
        } else if let Some(next) = &mut gate {
            // A drained gate left its events behind but no longer owns
            // their jobs. Only an unchanged, saved gate keeps its ID.
            next.restart();
        }
        if let Some(old) = active.as_ref().filter(|old| gate.as_ref() != Some(*old)) {
            train.isolating = None;
            train.refused = None;
            train.alarm = None;
            if let Some(batch) = train.live {
                self.check_train_enabled(&lane.repo, batch)?;
            }
            let withdrawn = old.members.iter().any(|m| {
                refused_visits.contains(&m.staged.pr)
                    || !asks.iter().any(|(ask, _)| ask.request == m.request)
                    || lane.visits.as_ref().is_some_and(|v| {
                        v.began(m.staged.pr).is_some() && !v.same_visit(m.staged.pr, &m.visit)
                    })
            });
            if let Some(batch) = train.live
                && let Some(next) = &gate
            {
                // Keep a valid gate through a pause. A withdrawal still
                // retires its jobs, with no replacement until work resumes.
                if batch.limit() == 0 && !withdrawn {
                    return self.hold_train(lane, asks, batch.held()).await;
                }
                // A changed prefix must fit anew. Preserve its order for
                // the next look after the old jobs have drained.
                if batch.limit() == 0
                    || (next.members != old.members && next.members.len() > batch.limit())
                {
                    gate = None;
                }
            }
            let replacement = gate
                .as_ref()
                .map_or(&old.members[0].staged.main, |g| &g.tip().merge);
            if withdrawn {
                self.keep_lease(&lane.repo, r, s).await?;
            }
            let reason = format!("ended: replaced by {replacement}");
            let stop = withdrawn.then(|| (reason.as_str(), seconds(s.figures.ask_seconds)));
            if self
                .cancellations
                .train_ended(self.hub.as_ref(), &lane.repo, old, &jobs, &answers, stop)
                .await?
                .is_none()
            {
                train.draining = Some(old.tip().merge.clone());
                plans.clear();
            } else {
                train.draining = None;
                if !train.plan_only {
                    // From here on nothing says what the old gate cost.
                    answers = self.mended(s, r, &lane.repo, old).await?;
                }
            }
        }
        if let Some(gate) = &gate {
            train.active = gate.members.len();
        }
        if let Some(gate) = gate.as_ref().filter(|g| g.unit_train())
            && let Some(tip) = plans.get(gate.width() - 1)
        {
            // Kept compiles resolve both files together, including the
            // reviewed plan of a unit absent from the comparison base.
            if cfg.is_none() || gate.search.is_some() {
                let remote = lane.remotes.as_ref().context("no Git remotes")?;
                (_, train.planned) = tip
                    .unit_plan(gate, async |files| remote.ws.texts(files).await)
                    .await?;
            }
            train.targets = gate.whole()?;
        }
        if let Some(first) = train.members.first() {
            let remote = lane.remotes.as_ref().context("no Git remotes")?;
            ensure!(
                remote.ws.remote_ref(&remote.forge, MAIN).await?.as_ref() == Some(&first.main),
                "main moved during train formation"
            );
        }
        // New asks may follow the snapshot. Every original ask must still
        // occupy its original queue position, regardless of admission order.
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
        journal.refresh().await?;
        let queue = journal.queue().asks();
        ensure!(
            journal.lease_token() == lease
                && asks.iter().all(|(a, (i, _))| queue.get(i - 1) == Some(a))
                && journal.train() == order
                && journal.train_gate() == active.as_ref()
                && journal.train_jobs() == &jobs
                && journal.train_answers() == &answers
                && journal.train_wait() == recheck.as_ref(),
            "train queue changed"
        );
        if train.live.is_some() && active.is_none() && (gate.is_some() || recheck.is_some()) {
            let current = self.settings.current();
            ensure!(
                (current.train_repositories.contains(&lane.repo)
                    || (current.write_v5 && lane.batch.single()))
                    && current.recipe_limits(&lane.repo) == limits,
                "train admission changed"
            );
            if let Some(recheck) = &recheck {
                let unsettled = statuses
                    .iter()
                    .filter(|(_, _, judged)| {
                        !judged.prefix_conflict && judged.standing.train_recheck_pending()
                    })
                    .map(|(ask, _, _)| ask.request.as_str())
                    .collect();
                lane.train_recheck_at = recheck.until(
                    self.now(),
                    current.figures.train_recheck_seconds,
                    &unsettled,
                );
                if lane.train_recheck_at.is_some() {
                    train.active = 0;
                    train.isolating = Some("waiting for the previous train on the new main".into());
                    gate = None;
                    // Keep the previous admissions in place across every look,
                    // including looks where none of them can stage yet.
                    let mut held = order.clone();
                    held.extend(
                        ready
                            .into_iter()
                            .filter(|member| !places.contains_key(&member.request)),
                    );
                    ready = held;
                }
            }
            if gate.is_some()
                && !capacity::admit(
                    self.hub.as_ref(),
                    journal,
                    &lane.repo,
                    current.figures.trains,
                )
                .await?
            {
                train.isolating = Some("waiting for a place under figures.trains".into());
                gate = None;
            }
        }
        if let Some(batch) = train.live {
            let replacing = (gate.is_some() && gate != active && train.draining.is_none())
                || (without_gate.is_some() && active.is_none() && !later);
            let mut enabled = self.check_train_enabled(&lane.repo, batch);
            if enabled.is_ok() && (replacing || (active.is_none() && recheck.is_some())) {
                let current =
                    Batch::for_repo(self.hub.as_ref(), &lane.repo, &self.settings.current())
                        .await?;
                if current != (batch, lane.flow_destination)
                    || (active.is_none()
                        && self.settings.current().recipe_limits(&lane.repo) != limits)
                {
                    enabled = Err(anyhow::anyhow!("train admission changed"));
                }
            }
            if let Err(e) = enabled {
                // No gate was saved. Leave the place free for another repository.
                if active.is_none() {
                    capacity::release(self.hub.as_ref(), journal, &lane.repo).await?;
                }
                return Err(e);
            }
        }
        train.again = train.draining.is_none()
            && ((active.is_some() && gate.is_none()) || (later && gate != active));
        if pinned_first {
            // Keep the admission order of the deferred asks for the next train.
            ready.extend(
                order
                    .iter()
                    .filter(|member| deferred.contains(member.request.as_str()))
                    .cloned(),
            );
        }
        let dispatch_free = active.is_none() && !later;
        let saved = if train.draining.is_some() {
            active
        } else {
            gate.clone()
        };
        // A denied place gives the proposed prefix no priority. A recheck
        // may already have restored the edit in the prior admission order.
        if let Some(edit) = parked
            && !ready.iter().any(|m| m.request == edit.request)
        {
            let at = saved.as_ref().map_or(0, |gate| gate.members.len());
            ready.insert(at, edit);
        }
        let waits: BTreeMap<_, _> = ready
            .iter()
            .filter_map(|m| m.recipe_wait.map(|waited| (m.staged.pr, waited)))
            .collect();
        // A due edit has the standalone gate's status. Until that gate
        // pins, keep the count for the same visit in the admission order.
        if saved.is_none()
            && let Some(first) = ready.first_mut()
            && let Some(old) = waiting.get(&first.request)
            && first.visit == old.visit
            && first.staged.head == old.staged.head
        {
            first.recipe_wait = old.recipe_wait;
        }
        journal.save_train(ready, saved, reviews).await?;
        reviews = journal.review_wait().clone();
        // Admission and release changed the revisions of the affected
        // entries. Keep this fenced snapshot for dispatch and isolation.
        let revised = journal.queue().asks().to_vec();
        for c in &mut candidates {
            c.ask = revised
                .iter()
                .find(|a| a.request == c.ask.request)
                .context("train member left")?;
        }
        train.refusals = journal.train_refusals();
        let mut failed = None;
        let answers = journal.train_answers().clone();
        let jobs = journal.train_jobs().clone();
        let spent = journal.train_spent();
        let mut kept_progress = None;
        let mut review = review::Check {
            minutes: 20,
            ..Default::default()
        };
        if let Some(gate) = &gate {
            for (ask, _, judged) in &statuses {
                if !gate.members.iter().any(|m| m.request == ask.request) {
                    continue;
                }
                review.held |= !judged.standing.only_gate_open() && !judged.standing.holds();
                if judged.standing.review_wait().is_some() {
                    review.missing.insert(ask.request.clone());
                    if let Some(flow) = &judged.standing.flow {
                        review.minutes = flow.minutes;
                    }
                }
            }
        }
        if let (Some(config), Some(batch), Some(current)) = (cfg, train.live, gate.as_ref())
            && train.draining.is_none()
            && !plans.is_empty()
            && current.search.is_none()
        {
            let view = &candidates[current.width() - 1].view;
            let events =
                complete_originals(&view.events, &view.passed).map_err(anyhow::Error::msg)?;
            let remote = lane.remotes.as_ref().context("no Git remotes")?;
            let look = ahead::Look {
                config,
                settings: s,
                remote,
                gate: current,
                later,
                pinned: pinned_first || (full_flow && successor_len > 0),
                batch,
                events: &events,
                compiled_events: &compiled_events,
                successor: successor_len,
            };
            let result = Box::pin(self.ahead(journal, look, train, &mut review)).await;
            if !later {
                lane.train_recheck_at = review.due;
            }
            kept_progress = Some(result?);
        } else if cfg.is_some()
            && journal.train_gate().is_none()
            && !journal.ahead().rows.is_empty()
            && journal.train_wait().is_none()
        {
            self.clean_ahead(journal, &s.figures, true).await?;
        }
        if let Some((index, failure)) = train.failed_compile.take() {
            train.again = true;
            let remote = lane.remotes.as_ref().context("no Git remotes")?;
            let prefix = journal
                .ahead()
                .rows
                .get(..=index)
                .context("lost failed prefix")?
                .to_vec();
            drop(slot);
            candidates.extend(following);
            let contributing = candidates.get(..=index).context("missing compile visits")?;
            let mut through = u64::MAX;
            for (row, candidate) in prefix.iter().zip(contributing) {
                let m = &row.member;
                ensure!(
                    candidate.ask.request == m.request,
                    "compile visit order changed"
                );
                let answered = &candidate.answered;
                through = through.min(candidate.view.through);
                let fresh = remote.ask(Some((m.staged.pr, &answered.issues))).await?;
                if fresh.receiver != answered.receiver
                    || !fresh.source.is_some_and(|v| {
                        v.head == m.staged.head
                            && v.visit == m.visit
                            && v.visit == answered.visit
                            && v.facts == answered.facts
                    })
                {
                    return Ok(());
                }
            }
            let main = &prefix[0].member.staged.main;
            if remote.ws.remote_ref(&remote.forge, MAIN).await?.as_ref() != Some(main) {
                return Ok(());
            }
            let made = self.history.lock().await.made();
            let mut slot = r.slot.lock().await;
            let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
            let record = failure.evidence(self.hub.as_ref()).await?;
            journal.refresh().await?;
            ensure!(
                journal.lease_token() == lease
                    && journal.train_gate() == gate.as_ref()
                    && journal.ahead().rows.starts_with(&prefix)
                    && prefix[index]
                        .jobs
                        .iter()
                        .any(|job| job.id == failure.request && job.build() == failure.build)
                    && prefix.iter().enumerate().all(|(i, row)| {
                        journal.train().get(i).is_some_and(|m| {
                            m.request == row.member.request
                                && m.staged == row.member.staged
                                && m.visit == row.member.visit
                        }) && revised.iter().any(|a| {
                            a.request == row.member.request
                                && a.head == row.member.staged.head
                                && journal.queue().asks().contains(a)
                        })
                    }),
                "compile prefix changed during refusal"
            );
            let member = &prefix[index].member;
            let ask = revised
                .iter()
                .find(|a| a.request == member.request)
                .context("failed member left")?;
            let why = format!("{failure}: {}", failure.told(&record));
            let (through, _) = self.train_tail(contributing, through).await?;
            ensure!(
                contributing.iter().all(|c| c.view.through <= through),
                "compile history moved back"
            );
            let aside = aside::set_aside(ask, &member.visit, (through, made), &why)?;
            self.check_train_figures(s, &lane.repo, lane.batch)?;
            journal
                .refuse_compile(ask, refused(ask, isolate::FAILED, &why, Some(main)), aside)
                .await?;
            return Ok(());
        }
        drop(slot);
        let mut passed = without_gate.filter(|_| dispatch_free).map(|group| {
            train.active = group.members.len();
            Box::new(TrainWork {
                stack: false,
                gate: group,
                passes: vec![],
            })
        });
        // Verdicts received since the first decision wake a new round.
        // This pass only updates admissions and statuses.
        if let Some(gate) = gate.filter(|_| !later && !plans.is_empty()) {
            let remote = lane.remotes.as_ref().context("no Git remotes")?;
            let index = gate.width() - 1;
            let view = &candidates[index].view;
            let plan = plans.swap_remove(index);
            ensure!(
                plan.platforms == gate.platforms,
                "different probe platforms"
            );
            let saved = (&jobs, &answers, spent);
            let progress = match kept_progress {
                Some(progress) => progress,
                None => {
                    let progress = self
                        .train_gate(s, r, remote, &gate, plan, view, saved, train)
                        .await?;
                    if review.update(&mut reviews, self.now(), &progress) {
                        let mut slot = r.slot.lock().await;
                        let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
                        journal.save_review_wait(&gate, reviews).await?;
                    }
                    lane.train_recheck_at = review.due;
                    train.again |= review.expired;
                    progress
                }
            };
            match progress {
                Progress::Waiting => {}
                // Replacement can make the proof complete while a
                // superseded automatic test is still running.
                Progress::Passed(_)
                    if self
                        .cancellations
                        .train_ended(self.hub.as_ref(), &lane.repo, &gate, &jobs, &answers, None)
                        .await?
                        .is_none() =>
                {
                    train.draining = Some(gate.tip().merge.clone());
                }
                Progress::Passed(_) if review.held => {
                    train.isolating = Some(match lane.train_recheck_at {
                        Some(due) => format!(
                            "train gate passed, waiting for review until {}",
                            hgl_ai_kit::clock::utc_stamp(due)
                        ),
                        None if review.expired => "review wait expired, forming a new train".into(),
                        None => "train gate passed, waiting for landing proofs".into(),
                    });
                }
                Progress::Passed(work) => passed = Some(work),
                Progress::Narrow(failed) => {
                    if self
                        .isolate(s, r, remote, &gate, train, &candidates, failed)
                        .await?
                    {
                        train.again = true;
                        return Ok(());
                    }
                }
            }
        }
        // Both paths publish the same final judgement, then settle the
        // push before reporting a receiver refusal on line 9.
        if let Some(work) = passed {
            train.passed = true;
            if train.dispatch {
                let result =
                    Box::pin(self.dispatch_passed(lane, r, s, *work, &candidates, &mut statuses))
                        .await;
                match result {
                    Err(e) if e.is::<crate::journal::PushRefused>() => {
                        lane.refused_push = true;
                        let train = lane.train.as_mut().expect("preview");
                        train.refusals = train.refusals.saturating_add(1);
                        failed = Some(e);
                    }
                    other => return other,
                }
            } else {
                train.proofs = work.passes;
            }
        }
        let train = lane.train.as_mut().expect("preview");
        train.see_passed_over(asks.iter().map(|(ask, _)| ask), &lane.passed_over);
        let train = lane.train.as_ref().expect("preview");
        for (ask, place, mut judged) in statuses {
            train.describe(ask.pr, &mut judged);
            if let Some(e) = &failed
                && judged
                    .standing
                    .flow
                    .as_ref()
                    .is_some_and(|f| f.mark.is_some())
                && candidates.iter().any(|c| c.ask.request == ask.request)
            {
                judged.standing.replace(9, on(9, format!("{e:#}")));
            }
            if let Some(waited) = waits.get(&ask.pr) {
                judged
                    .standing
                    .replace(5, on(5, solo::reason(*waited, limits)));
            }
            let body = judged.status(ask, place)?;
            if lane.told.get(&ask.request) != Some(&body) {
                if let Some(note) = train.notes.get(&ask.pr) {
                    tracing::info!(repo=%ask.repo,pr=ask.pr,position=?train.members.iter().position(|m|m.pr==ask.pr).map(|i|i+1),work=%note,"stack progress");
                }
                self.tell(ask, &body).await?;
                lane.told.insert(ask.request.clone(), body);
            }
        }
        failed.map_or(Ok(()), Err)
    }
}

impl Lander {
    async fn dispatch_passed(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        work: TrainWork,
        candidates: &[Candidate<'_>],
        statuses: &mut [(&LandAsk, (usize, usize), Judged)],
    ) -> Result<()> {
        let live = lane.train.as_ref().expect("preview").live;
        if let Some(batch) = live {
            self.check_train_enabled(&lane.repo, batch)?;
        }
        for (ask, place, judged) in statuses {
            if candidates
                .iter()
                .any(|c| c.ask.request == ask.request && c.flow.is_some())
            {
                if !work.passes.is_empty() {
                    judged.standing.train_passed();
                }
                let body = judged.status(ask, *place)?;
                if lane.told.get(&ask.request) != Some(&body) {
                    self.tell(ask, &body).await?;
                    lane.told.insert(ask.request.clone(), body);
                }
            }
        }
        let remote = lane.remotes.as_ref().context("no Git remotes")?;
        let mark = lane.mark.take().context("no train mark")?;
        Box::pin(self.land_train(s, r, remote, mark, work, candidates, live)).await
    }

    fn check_train_enabled(&self, repo: &str, batch: Batch) -> Result<()> {
        let current = self.settings.current();
        ensure!(
            (current.train_repositories.contains(repo) || (batch.single() && current.write_v5))
                && batch.host_allows(current.figures.batch),
            "train dispatch paused"
        );
        let file = landing_file(&current)?;
        ensure!(!follow::is_followed(&file, repo), follow::REFUSED);
        Ok(())
    }

    /// The same, and that a red train may still cost what these settings say. Asked right
    /// before a refusal or a send, as a look can take long.
    fn check_train_figures(&self, s: &Settings, repo: &str, batch: Batch) -> Result<()> {
        self.check_train_enabled(repo, batch)?;
        ensure!(
            self.settings.current().figures.red_builds == s.figures.red_builds,
            "figures.red_builds changed"
        );
        Ok(())
    }

    /// The gate of a train, or a probe of one. `figures.red_builds` bounds what a red one
    /// costs beyond its first gate. Past it the train waits for a person.
    #[allow(clippy::too_many_arguments)]
    async fn train_gate(
        &self,
        s: &Settings,
        r: &Repo,
        remote: &Remotes,
        active: &TrainGate,
        tip: Tip,
        view: &View,
        (jobs, answers, (before, charged)): (&TrainJobs, &plan::Asked, (usize, bool)),
        train: &mut Train,
    ) -> Result<Progress> {
        let originals =
            complete_originals(&view.events, &view.passed).map_err(anyhow::Error::msg)?;
        let repo = tip.ask.repo.clone();
        let mended;
        let answers = match train.plan_only {
            true => answers,
            false => {
                mended = self.mended(s, r, &repo, active).await?;
                &mended
            }
        };
        let most = s.figures.red_builds;
        let spent = Cost::of(jobs, answers, charged);
        let cost = before + spent.extra();
        let proof = tip
            .prove(
                (self.hub.as_ref(), &self.cancellations),
                active,
                &train.planned,
                (jobs, answers),
                &originals,
                seconds(s.figures.retry_seconds),
            )
            .await?;
        let waits = match proof {
            Proof::Passed(_) if active.search.is_some() && most == 0 => {
                train.hold(active, (cost, 0), most);
                return Ok(Progress::Waiting);
            }
            Proof::Passed(passes) if active.search.is_some() => {
                return Ok(Progress::Narrow(Probe {
                    passes,
                    ..Probe::default()
                }));
            }
            Proof::Passed(passes) => {
                return Ok(Progress::Passed(Box::new(TrainWork {
                    gate: active.clone(),
                    stack: false,
                    passes,
                })));
            }
            Proof::Waiting(waits) => waits,
        };
        train.refused = waits.why;
        if train.plan_only {
            return Ok(Progress::Waiting);
        }
        if waits.stuck {
            let why = train.refused.take().unwrap_or_default();
            let then = "Nothing is asked for until that is mended. A drop of a member gives the \
                        rest a new gate";
            train.stop(&why, then);
            return Ok(Progress::Waiting);
        }
        if !waits.failures.is_empty() {
            // Then a person decides, also in a search that began before.
            if most == 0 {
                train.hold(active, (cost, 0), most);
                return Ok(Progress::Waiting);
            }
            return Ok(Progress::Narrow(Probe {
                failures: waits.failures,
                ..Probe::default()
            }));
        }
        let requests =
            train.affordable(active, &spent, (cost, most), waits.requests, waits.running);
        if !requests.is_empty() {
            self.send_train(s, r, remote, &repo, active, requests, train.live)
                .await?;
        }
        Ok(Progress::Waiting)
    }

    /// A saved answer can deny a build that the builder records as this gate's own, where the
    /// reply was lost or damaged. The record counts, and the answer is corrected.
    async fn mended(
        &self,
        s: &Settings,
        r: &Repo,
        repo: &str,
        active: &TrainGate,
    ) -> Result<plan::Asked> {
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, repo, &s.figures).await?;
        self.mend_answers(journal, repo, active).await?;
        Ok(journal.train_answers().clone())
    }

    async fn mend_answers(
        &self,
        journal: &mut Journal,
        repo: &str,
        active: &TrainGate,
    ) -> Result<()> {
        let (head, base) = (&active.tip().merge, &active.members[0].staged.main);
        let mut own = plan::Asked::new();
        for (id, job) in journal.train_jobs() {
            let Some((owner, plan::Told::Late { .. } | plan::Told::Refused { .. })) =
                journal.train_answers().get(id)
            else {
                continue;
            };
            let key = format!("doc.builder.build.{}", job.build);
            let doc = self.hub.doc_get(&key).await?;
            if doc.is_some_and(|doc| {
                plan::owns_gate(&doc.value, repo, head, base, job.target(), &job.build, id)
            }) {
                own.insert(id.clone(), (owner.clone(), plan::Told::Accepted));
            }
        }
        if own.is_empty() {
            return Ok(());
        }
        journal.refresh().await?;
        journal.save_train_answers(active, own).await
    }

    /// Keep the tip on the forge, save each job, then send them together.
    #[allow(clippy::too_many_arguments)]
    async fn send_train(
        &self,
        s: &Settings,
        r: &Repo,
        remote: &Remotes,
        repo: &str,
        active: &TrainGate,
        requests: Vec<Draft>,
        live: Option<Batch>,
    ) -> Result<()> {
        let head = &active.tip().merge;
        let owner = active.request()?;
        let name = crate::landing::ahead_ref(head);
        match remote.ws.remote_ref(&remote.forge, &name).await? {
            Some(at) => ensure!(at == *head, "unexpected train ref"),
            None => {
                if let Some(batch) = live {
                    self.check_train_enabled(repo, batch)?;
                }
                remote.keep_ahead(head).await?
            }
        }
        ensure!(
            remote.ws.remote_ref(&remote.forge, MAIN).await?.as_ref()
                == Some(&active.members[0].staged.main),
            "main moved before train gate"
        );
        let mut slot = r.slot.lock().await;
        ensure!(slot.held_fence().is_some(), "train ref is not fenced");
        let journal = self.journal(&mut slot, repo, &s.figures).await?;
        journal.refresh().await?;
        if let Some(batch) = live {
            self.check_train_figures(s, repo, batch)?;
        }
        let until = hgl_ai_kit::clock::whole_second_up(self.now() + seconds(s.figures.ask_seconds));
        let previous = journal.train_jobs().clone();
        journal.sending_train(active, &requests, until).await?;
        if let Some(batch) = live
            && let Err(paused) = self.check_train_figures(s, repo, batch)
        {
            journal.unsent_train(active, previous).await?;
            return Err(paused);
        }
        drop(slot);
        let mut replies = plan::Asked::new();
        let mut error = None;
        for answer in join_all(
            requests
                .into_iter()
                .map(|request| self.send(s, request, until)),
        )
        .await
        {
            match answer {
                Ok((id, told)) => {
                    replies.insert(id, (owner.clone(), told));
                }
                Err(e) => error = Some(e),
            }
        }
        if !replies.is_empty() {
            let mut slot = r.slot.lock().await;
            let journal = self.journal(&mut slot, repo, &s.figures).await?;
            journal.refresh().await?;
            journal.save_train_answers(active, replies).await?;
        }
        error.map_or(Ok(()), Err)
    }
}

struct Candidate<'a> {
    alone: bool,
    flow: Option<crate::flow::Flow>,
    ask: &'a LandAsk,
    answered: Asked,
    view: View,
    /// What it changes, which chose its gate.
    unit: String,
    scope: Vec<String>,
    rows: Value,
}

impl<'a> Candidate<'a> {
    fn new(
        ask: &'a LandAsk,
        answered: Asked,
        view: View,
        judged: &Judged,
        alone: bool,
        flow: Option<&crate::flow::Flow>,
    ) -> Self {
        Self {
            alone,
            flow: flow.cloned(),
            ask,
            answered,
            view,
            unit: judged.targets[0].unit.clone(),
            scope: judged.scope.clone(),
            rows: judged.rows.clone(),
        }
    }
}

fn gate_free(candidates: &[Candidate<'_>]) -> bool {
    !candidates.is_empty()
        && candidates.iter().all(|c| c.flow.is_some())
        && !crate::flow::Flow::gate(candidates.iter().filter_map(|c| c.flow.as_ref()))
}

fn concerns(candidates: &[Candidate<'_>], m: &Message) -> bool {
    candidates
        .iter()
        .any(|c| m.place.seq > c.view.through && c.view.concerns(m))
}

impl Lander {
    async fn train_tail(&self, candidates: &[Candidate<'_>], through: u64) -> Result<(u64, bool)> {
        let place = self.newest().await?;
        ensure!(place >= through, "train event history moved back");
        let mut turns = false;
        for seq in through + 1..=place {
            let event = self.attempt_event(seq).await?;
            ensure!(!concerns(candidates, &event), "news during train decision");
            turns |= event.env.kind == "evt.bridge.turn";
        }
        Ok((place, turns))
    }

    #[allow(clippy::too_many_arguments)]
    async fn land_train(
        &self,
        s: &Settings,
        r: &Repo,
        remote: &Remotes,
        mark: String,
        work: TrainWork,
        candidates: &[Candidate<'_>],
        live: Option<Batch>,
    ) -> Result<()> {
        let repo = &candidates.first().context("empty train")?.ask.repo;
        let full = s.full(repo);
        let empty = Works::new();
        let holds = || self.settings.current().hold_labels;
        let news = || {
            r.heard
                .lock()
                .expect("heard")
                .iter()
                .flatten()
                .any(|m| concerns(candidates, m))
        };
        let last = candidates
            .iter()
            .map(|c| c.view.through)
            .min()
            .context("no train history")?;
        let scopes: Vec<Vec<_>> = candidates
            .iter()
            .map(|c| c.scope.iter().map(String::as_str).collect())
            .collect();
        let mut checks = Vec::new();
        for ((c, scope), member) in candidates.iter().zip(&scopes).zip(&work.gate.members) {
            let gate = Self::decision_gate(
                s,
                Ok(&c.answered),
                &c.view,
                scope,
                &full,
                &c.unit,
                &c.rows,
                &empty,
                &holds,
                &news,
                &|| Box::pin(async { Ok(()) }),
            );
            // Do not block a withdrawal while the forge refreshes risk.
            let proving = {
                let mut slot = r.slot.lock().await;
                ensure!(slot.fenced, "lost train fence");
                let journal = self.journal(&mut slot, repo, &s.figures).await?;
                journal.proving(remote, &gate, &member.staged).await?
            };
            let proof = proving.wait(&gate).await?;
            checks.push(MemberCheck {
                planned: c.flow.as_ref(),
                ask: c.ask,
                gate,
                proof,
                through: c.view.through,
            });
        }
        let mut slot = r.slot.lock().await;
        ensure!(slot.fenced, "lost train fence");
        let journal = self.journal(&mut slot, repo, &s.figures).await?;
        let through = Cell::new(last);
        let tail = async || {
            let (place, turns) = self.train_tail(candidates, through.get()).await?;
            through.set(place);
            Ok((place, turns))
        };
        *r.heard.lock().expect("heard") = Some(Vec::new());
        let stack = work.stack;
        let allowed = || {
            ensure!(
                s.write_v5 == self.settings.current().write_v5,
                "v5 writer setting changed"
            );
            ensure!(
                s.write_scoped == self.settings.current().write_scoped,
                "scoped writer setting changed"
            );
            if stack {
                let now = self.settings.current();
                ensure!(
                    now.figures.stack_ahead > 0 && !now.train_repositories.contains(repo),
                    "stack landing disabled"
                );
            }
            if let Some(batch) = live {
                self.check_train_enabled(repo, batch)
            } else {
                Ok(())
            }
        };
        let result = journal
            .dispatch_train(remote, mark, work, &checks, tail, allowed)
            .await;
        *r.heard.lock().expect("heard") = None;
        self.settle(journal, remote, |j| self.show_count(repo, j))
            .await?;
        self.show_count(repo, journal);
        if candidates.iter().any(|c| {
            journal
                .queue()
                .asks()
                .iter()
                .any(|a| a.request == c.ask.request)
        }) {
            if let Err(e) = result {
                if e.is::<crate::journal::PushRefused>()
                    && let Some(action) = journal.flow_retry().await
                {
                    return Err(e.context(action));
                }
                return Err(e);
            }
            anyhow::bail!("train did not land");
        }
        Ok(())
    }
}
