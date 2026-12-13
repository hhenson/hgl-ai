//! A dispatch describes the latest attempt for an exact pair. A previous
//! attempt or another projected base can still be building the same tree.
use super::*;
use crate::builds::outstanding;
use hgl_ai_proto::build::Platform;

#[derive(Default)]
pub(super) struct Active {
    pub stopping: BTreeSet<String>,
    jobs: Vec<Job>,
}

struct Job {
    pair: String,
    platform: Platform,
    tree: Option<String>,
    id: String,
}

impl Active {
    pub async fn read(
        bus: &Bus,
        forge: &impl Forge,
        lock: &LandLock,
        repo: &str,
        recipe: u64,
        open: &BTreeSet<u64>,
        known: &BTreeMap<String, String>,
    ) -> Result<Self> {
        let mut pending = Vec::new();
        let mut missing: BTreeSet<_> = known.keys().collect();
        // Placement filters (fresh heartbeat, free slots, SDKs) do not
        // decide which lanes can already be executing a job.
        let builders = bus.builders().await?;
        for builder in &builders {
            for (_, job) in outstanding(bus, builder).await? {
                let Some(name) = job.verdict.as_deref() else {
                    continue;
                };
                if job.repo != repo || verdict_platform(name) != Some(builder.platform) {
                    continue;
                }
                let Some(run) = store::run_get(bus, &job.id).await.map_err(store_err)? else {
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
                let want = Want {
                    repo,
                    pr: job.issue,
                    name,
                    head: &job.head,
                    main: job.base.as_deref().expect("validated gate job"),
                    recipe: run.recipe_rev.unwrap_or(recipe),
                };
                let pair = want.pair(builder.platform);
                missing.remove(&pair);
                pending.push((pair, job.issue, job.at_ready, run));
            }
        }
        // The heartbeat can expire mid-build. For a missing lane use the
        // durable dispatch. Fence a lost queued delivery before replacing it;
        // if the builder has started, continue following its actual run.
        for pair in missing {
            let Some(entry) = bus.state_get(pair).await? else {
                continue;
            };
            let d: Dispatch = serde_json::from_str(&entry.value)
                .map_err(|_| invalid("unreadable gate build request"))?;
            let Some(pr) = d.pr else { continue };
            if d.repo.as_deref() != Some(repo)
                || builders.iter().any(|b| b.label == d.asked.builder)
            {
                continue;
            }
            let Some(run) = store::run_get(bus, &d.asked.id).await.map_err(store_err)? else {
                continue;
            };
            if run.status.is_final()
                || run.repo != repo
                || run.issue != Some(pr)
                || run.head.as_ref() != Some(&d.asked.head)
                || run.base.as_ref() != Some(&d.asked.main)
            {
                continue;
            }
            if run.status == BuildStatus::Queued
                && d.asked_ahead
                && !builders.iter().any(|b| b.label == run.host)
                && cancel_obsolete(bus, repo, pair, Some(&run.id), lock)
                    .await?
                    .is_none()
            {
                continue;
            }
            pending.push((pair.clone(), pr, d.asked_ahead, run));
        }
        let mut active = Self::default();
        let mut ended = BTreeMap::new();
        for (pair, pr, at_ready, run) in pending {
            if at_ready && !open.contains(&pr) {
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
                    if let Some(id) = cancel_obsolete(bus, repo, &pair, Some(&run.id), lock).await?
                    {
                        active.stopping.insert(id);
                    } else if run.status == BuildStatus::Queued {
                        continue;
                    }
                }
            }
            if run.recipe_rev.is_none_or(|rev| rev == recipe) {
                active.jobs.push(Job {
                    tree: run.tree.or_else(|| known.get(&pair).cloned()),
                    pair,
                    platform: run.platform,
                    id: run.id,
                });
            }
        }
        Ok(active)
    }

    /// Retain the real pair for cancellation and retry. Never manufacture a
    /// verdict or transfer ownership of a build from one pair to another.
    pub fn matching(&self, pair: &str, platform: Platform, tree: &str) -> Option<(&str, &str)> {
        self.jobs
            .iter()
            .find(|j| j.platform == platform && (j.pair == pair || j.tree.as_deref() == Some(tree)))
            .map(|j| (j.pair.as_str(), j.id.as_str()))
    }
}
