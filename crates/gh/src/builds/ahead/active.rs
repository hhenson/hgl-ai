//! A dispatch describes the latest attempt for an exact pair. A previous
//! attempt or another projected base can still be building the same tree.
use super::*;
use crate::builds::{VerdictSource, alive, keeps_queue, live_builders, outstanding, read};
use hgl_ai_proto::build::{BuilderRecord, Platform, Summary};

#[derive(Default)]
pub(super) struct Active {
    pub stopping: BTreeSet<String>,
    jobs: Vec<Job>,
}

struct Job {
    pair: String,
    pr: u64,
    name: String,
    platform: Platform,
    tree: Option<String>,
    source: VerdictSource,
    requires_base: bool,
    /// Root tree of the base the builder prepared; absent until it has.
    base_tree: Option<String>,
    at_ready: bool,
    replayable: bool,
    id: String,
}

struct Pending {
    run: Summary,
    revision: u64,
    name: String,
    at_ready: bool,
    replayable: bool,
}

impl Pending {
    fn want(&self, recipe: u64) -> Want<'_> {
        Want {
            forge: None,
            repo: &self.run.repo,
            pr: self.run.issue.expect("validated gate job"),
            name: &self.name,
            head: self.run.head.as_deref().expect("validated gate job"),
            main: self.run.base.as_deref().expect("validated gate job"),
            recipe: self.run.recipe_rev.unwrap_or(recipe),
        }
    }

    /// Apply the gate's lost-build tests to this attempt, even when the
    /// dispatch now names a later one. A sleeping lane retains its jobs.
    async fn viable(&self, bus: &Bus, builders: &[BuilderRecord], want: &Want<'_>) -> Result<bool> {
        let label = &self.run.host;
        if builders
            .iter()
            .any(|b| &b.label == label && !b.power.awake())
        {
            return Ok(true);
        }
        if !alive(builders, label)
            || self.run.status == BuildStatus::Queued && !keeps_queue(builders, label)
        {
            return Ok(false);
        }
        let (_, verdict) = read(bus, &want.key(), want).await?;
        Ok(!verdict.is_some_and(|v| {
            v.id.as_ref() == Some(&self.run.id)
                && v.is_for(want.head, want.main)
                && v.expired(&hgl_ai_proto::utc_now_stamp())
        }))
    }

    /// A returning builder must not start a lost delivery after failover.
    /// A concurrent start or handoff invalidates this look before dispatch.
    async fn cancel(self, bus: &Bus, lock: &LandLock, reason: &'static str) -> Result<()> {
        lock.confirm("cancel obsolete queued delivery").await?;
        store::cancel_queued_revision_for(bus, self.run, self.revision, reason)
            .await
            .map_err(store_err)?;
        Ok(())
    }
}

impl Job {
    /// Whether this job's comparison steps read the base `main` whose root tree is `tree`,
    /// by the rule its pass is then reused under (hgl-ai#2932).
    fn compares_with(&self, main: &str, tree: Option<&str>) -> bool {
        !self.requires_base
            || self.source.base == main
            || (tree.is_some() && self.base_tree.as_deref() == tree)
    }
}

impl Active {
    pub async fn read(
        bus: &Bus,
        forge: &impl Forge,
        retire: Option<(&LandLock, &BTreeSet<u64>)>,
        request: &Replacement<'_>,
        record: &Record,
    ) -> Result<Self> {
        let (repo, recipe) = (request.repo, request.recipe);
        let mut pending = BTreeMap::new();
        let builders = live_builders(bus).await?;
        for builder in &builders {
            for (_, job) in outstanding(bus, builder).await? {
                let Some(name) = job.verdict else { continue };
                if job.repo != repo || verdict_platform(&name) != Some(builder.platform) {
                    continue;
                }
                let Some((run, revision)) =
                    store::run_revision(bus, &job.id).await.map_err(store_err)?
                else {
                    continue;
                };
                if run.status.is_final()
                    || run.repo != repo
                    || run.host != builder.label
                    || run.platform != builder.platform
                    || run.head.as_ref() != Some(&job.head)
                    || run.base != job.base
                    || run.issue != Some(job.issue)
                {
                    continue;
                }
                pending.insert(
                    job.id,
                    Pending {
                        run,
                        revision,
                        name,
                        at_ready: job.at_ready,
                        replayable: job.at_ready && job.train_base.is_empty(),
                    },
                );
            }
        }

        // A vanished lane still owes retirement. Superseded IDs survive
        // queue replacement even when the dispatch has since changed.
        for pair in record.trees.keys().chain(record.running.keys()) {
            let (id, at_ready, name) = if let Some(id) = record.running.get(pair) {
                (id.clone(), true, None)
            } else {
                let Some(entry) = bus.state_get(pair).await? else {
                    continue;
                };
                let d: Dispatch = serde_json::from_str(&entry.value)
                    .map_err(|_| invalid("unreadable gate build request"))?;
                if d.repo.as_deref() != Some(repo)
                    || builders.iter().any(|b| b.label == d.asked.builder)
                {
                    continue;
                }
                (
                    d.asked.id,
                    // An unsent Ready intent may be adopted at landing priority.
                    d.asked_ahead || d.ahead_priority || (d.sent && d.at_ready),
                    d.name,
                )
            };
            if pending.contains_key(&id) {
                continue;
            }
            check_build_id(&id)?;
            let Some((run, revision)) = store::run_revision(bus, &id).await.map_err(store_err)?
            else {
                continue;
            };
            if run.status.is_final()
                || run.repo != repo
                || run.head.is_none()
                || run.base.is_none()
                || run.issue.is_none()
            {
                continue;
            }
            let name = name.unwrap_or_else(|| run.platform.to_string());
            let job = Pending {
                run,
                revision,
                name,
                at_ready,
                replayable: false,
            };
            if job.want(recipe).pair(job.run.platform) == *pair {
                pending.insert(id, job);
            }
        }

        let mut active = Self::default();
        let mut ended = BTreeMap::new();
        for (id, job) in pending {
            let want = job.want(recipe);
            let pr = want.pr;
            if let Some((lock, open)) = retire
                && job.at_ready
                && !open.contains(&pr)
            {
                // Loss of eligibility (hold, draft, findings) is not closure.
                if let std::collections::btree_map::Entry::Vacant(e) = ended.entry(pr) {
                    let closed = match forge.land_pull(repo, pr).await {
                        Ok(p) => p.merged || p.state == "closed",
                        Err(e) => {
                            tracing::warn!(
                                repo,
                                pr,
                                "keeping build until closure is confirmed: {e}"
                            );
                            false
                        }
                    };
                    e.insert(closed);
                }
                if ended[&pr] {
                    if job.run.status == BuildStatus::Queued {
                        job.cancel(bus, lock, store::CLOSED).await?;
                    } else {
                        // A landing can take over a running Ready job, and
                        // the dispatch may already name a newer attempt.
                        active.stopping.insert(id);
                    }
                    continue;
                }
            }
            let pair = want.pair(job.run.platform);
            if !Box::pin(job.viable(bus, &builders, &want)).await? {
                if let Some((lock, _)) = retire
                    && job.run.status == BuildStatus::Queued
                    && job.at_ready
                {
                    job.cancel(bus, lock, store::LOST).await?;
                }
                continue;
            }
            if want.recipe == recipe {
                let mut tree = job
                    .run
                    .tree
                    .clone()
                    .or_else(|| record.trees.get(&pair).cloned());
                if tree.is_none()
                    && !job.at_ready
                    && let Some(entry) = bus.state_get(&pair).await?
                {
                    let d: Dispatch = serde_json::from_str(&entry.value)
                        .map_err(|_| invalid("unreadable gate build request"))?;
                    if d.asked.id == id && want.matches(&d.asked) {
                        tree = d.tree;
                    }
                }
                active.jobs.push(Job {
                    requires_base: request.base_required.contains(&job.run.platform),
                    base_tree: job.run.base_tree.clone(),
                    source: VerdictSource {
                        head: want.head.to_owned(),
                        base: want.main.to_owned(),
                    },
                    at_ready: job.at_ready,
                    replayable: job.replayable,
                    tree,
                    pair,
                    pr,
                    name: job.name,
                    platform: job.run.platform,
                    id,
                });
            }
        }
        Ok(active)
    }

    /// Before checkout a Ready outside the queue has no recorded tree. Only
    /// replay a different pair for a requested PR. Its old main is normally
    /// already present in the manual gate's fetch.
    pub async fn recover_ready(
        &mut self,
        positions: &[Position],
        dir: Option<&std::path::Path>,
        trees: &LandingTrees,
    ) {
        for job in &mut self.jobs {
            let VerdictSource { head, base } = &job.source;
            if !job.replayable
                || job.tree.is_some()
                || !positions
                    .iter()
                    .any(|p| !p.skip && p.pr == job.pr && (&p.head != head || &p.base != base))
            {
                continue;
            }
            if let Some(dir) = dir
                && let Ok(Prediction::Clean(tree)) = history::merge_tree(dir, base, head).await
            {
                job.tree = Some(tree);
            } else {
                job.tree = trees.of(head, base).await;
            }
        }
    }

    /// Avoid fetching Git on an ordinary Ready without a previous manual job.
    pub async fn other_pair(
        &self,
        want: &Want<'_>,
        trees: &LandingTrees,
    ) -> Option<(&str, &VerdictSource)> {
        let platform = verdict_platform(want.name)?;
        let pair = want.pair(platform);
        let candidates: Vec<_> = self
            .jobs
            .iter()
            .filter(|job| {
                job.pr == want.pr
                    && job.name == want.name
                    && job.platform == platform
                    && job.pair != pair
                    // An unread base tree is ruled out before Git is.
                    && (job.base_tree.is_some() || job.compares_with(want.main, None))
                    // A newer Ready cancels superseded Ready jobs. Manual
                    // jobs survive a head change and can still judge the tree.
                    && (!job.at_ready || job.source.head == want.head)
                    && job.tree.is_some()
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }
        let tree = trees.of(want.head, want.main).await?;
        let base = if candidates
            .iter()
            .all(|job| job.compares_with(want.main, None))
        {
            None
        } else {
            trees.base_tree(want.main).await
        };
        candidates
            .into_iter()
            .find(|job| {
                job.tree.as_ref() == Some(&tree) && job.compares_with(want.main, base.as_deref())
            })
            .map(|job| (job.id.as_str(), &job.source))
    }

    /// Exact dispatches can be shared across PRs. Tree verdicts live
    /// under a single PR and verdict name, so only that gate can reuse one.
    pub fn matching(
        &self,
        want: &Want<'_>,
        platform: Platform,
        pos: &Position,
    ) -> Option<(&str, &str)> {
        let pair = want.pair(platform);
        self.jobs
            .iter()
            .find(|j| j.pair == pair)
            .or_else(|| {
                self.jobs.iter().find(|j| {
                    j.pr == want.pr
                        && j.name == want.name
                        && j.platform == platform
                        && j.compares_with(want.main, pos.base_tree.as_deref())
                        && j.tree.as_ref() == Some(&pos.tree)
                })
            })
            .map(|j| (j.pair.as_str(), j.id.as_str()))
    }
}
