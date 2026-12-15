//! Task receipts name an issue, not a PR. A full build can also target
//! another ref. Remember which active jobs we actually saw on a PR head.
use std::collections::BTreeMap;

use hgl_ai_build_client::{request, store, summary};
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{BuildJob, BuildStatus, BuilderRecord, Summary, run_key};
use hgl_ai_proto::{KEY_COORD_TASK_HEADS as KEY, Kind, Seat, TreeRecord, check_head};
use serde::{Deserialize, Serialize};

use crate::{Result, Settings, forge::Forge, guard::Guard, state, table::PrInfo};

#[derive(Serialize, Deserialize)]
struct Observed {
    #[serde(flatten)]
    binding: Binding,
    // Only for expiry of an unclaimed job. A reoffer changes the sequence.
    #[serde(default)]
    seq: u64,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Binding {
    repo: String,
    pr: u64,
    branch: String,
    head: String,
    sender: Seat,
    issue: u64,
}

fn task_branch<'a>(job: &BuildJob, sender: &Seat, trees: &'a [TreeRecord]) -> Option<&'a str> {
    if job.measurement
        || job.worktree
        || job.verdict.is_some()
        || job.steps.is_some()
        || job.notify.as_ref() != Some(sender)
        || job.requester != sender.as_str()
    {
        return None;
    }
    let tree = state::current_implementor(trees, &job.repo, job.issue)?;
    let branch = tree.branch.as_deref()?;
    (tree.seat == *sender
        && state::current_trees(trees, &job.repo, job.issue)
            .iter()
            .all(|t| t.branch.as_deref() == Some(branch)))
    .then_some(branch)
}

fn matches_run(job: &BuildJob, label: &str, run: &Summary) -> bool {
    run.builder_job
        && !run.worktree
        && run.host == label
        && run.repo == job.repo
        && run.issue == Some(job.issue)
        && run.head.as_ref() == Some(&job.head)
        && run.base == job.base
        && run.requester.as_ref() == Some(&job.requester)
}

struct Delivery<'a> {
    builder: &'a BuilderRecord,
    seq: u64,
    job: BuildJob,
    stamp: String,
    sender: Seat,
}

impl Delivery<'_> {
    /// Reoffers and sleep handoffs are signed by the coordinator. Follow their
    /// decreasing source sequences to the original, verified build note.
    /// An expired link or a different envelope cannot establish authorship.
    async fn submitter(&self, bus: &Bus, coord: &Seat) -> Result<Option<Seat>> {
        if self.sender != *coord {
            return Ok(Some(self.sender.clone()));
        }
        let job = &self.job;
        let Some(m) = bus.build_movement(&job.id).await? else {
            return Ok(None);
        };
        if !m.owns_delivery(job, &self.builder.label, self.seq) {
            return Ok(None);
        }
        let prefix = format!("reoffer-{}-", job.id);
        let mut seq = self.seq;
        let mut automatic = false;
        let mut inbox = Some(self.builder.inbox.clone());
        while seq > 0 {
            let (page, _) = bus.read_note_history_page_with_ids(seq, 1).await?;
            let Some((item, msg)) = page.into_iter().next() else {
                break;
            };
            if item.seq != seq
                || inbox.as_ref().is_some_and(|i| i != &item.note.recipient)
                || item.note.kind != Kind::Build
                || job.check(&item.note).is_err()
                || serde_json::from_str::<BuildJob>(&item.note.body)
                    .ok()
                    .as_ref()
                    != Some(job)
                || automatic && !request::automatic(&job.id, msg.as_deref())
            {
                break;
            }
            if item.note.sender != *coord {
                return Ok(Some(item.note.sender));
            }
            // Sleep expiry also moves pinned jobs. Only a load reoffer
            // requires its source delivery to have opted into routing.
            let Some(id) = msg else { break };
            automatic = id.starts_with(&prefix);
            let Some(through) = id
                .strip_prefix(&prefix)
                .or_else(|| id.strip_prefix("sleep-build-"))
                .and_then(|n| n.parse::<u64>().ok())
                .filter(|n| *n < seq && (seq != self.seq || *n == m.through))
            else {
                break;
            };
            inbox = if seq == self.seq {
                m.from
                    .as_deref()
                    .map(hgl_ai_proto::build::builder_inbox)
                    .transpose()?
            } else {
                None
            };
            seq = through;
        }
        Ok(None)
    }

    async fn owns(&self, bus: &Bus, branch: &str) -> std::result::Result<bool, store::StoreError> {
        Ok(
            task_branch(&self.job, &self.sender, &bus.trees_strict().await?) == Some(branch)
                && request::owns_delivery(bus, &self.job, &self.builder.label, self.seq).await?,
        )
    }

    async fn stop(
        &self,
        bus: &Bus,
        pull: &PrInfo,
        revision: u64,
        unique: bool,
    ) -> std::result::Result<(), store::StoreError> {
        let job = &self.job;
        if revision == 0 {
            // No claim to identify the winning delivery yet. Only a unique
            // envelope can retire an untouched run. Never reopen a trimmed one.
            if !unique || !self.owns(bus, &pull.branch).await? {
                return Ok(());
            }
            let mut queued = request::queued(job, self.builder);
            queued.started_at.clone_from(&self.stamp);
            queued.recipe_rev = job.recipe_rev;
            let stopped = summary::not_run(queued, store::CANCELLED);
            return store::run_update_revision(bus, &stopped, 0).await.map(drop);
        }
        let reason = format!("superseded by a Ready at {}", &pull.row.head[..12]);
        store::cancel_checked(
            bus,
            &job.id,
            Some(revision),
            Some(&reason),
            |run, claimed| {
                let matches = matches_run(job, &self.builder.label, run)
                    && match run.status {
                        BuildStatus::Running => claimed == Some(self.seq),
                        BuildStatus::Queued => claimed.map_or(unique, |seq| seq == self.seq),
                        _ => false,
                    };
                async move { Ok(matches && self.owns(bus, &pull.branch).await?) }
            },
        )
        .await?;
        Ok(())
    }
}

pub(crate) async fn tasks<F: Forge>(
    forge_for: impl Fn(&str) -> Result<F>,
    s: &Settings,
    bus: &Bus,
    pulls: &[PrInfo],
) -> Result<()> {
    if pulls.is_empty() {
        return Ok(());
    }
    let trees = bus.trees_strict().await?;
    let builders = bus.builders().await?;
    let mut deliveries = BTreeMap::<String, Vec<Delivery>>::new();
    let mut complete = true;
    for builder in &builders {
        let jobs = match bus.builder_deliveries(&builder.inbox).await {
            Ok(jobs) => jobs,
            Err(e) => {
                tracing::warn!(lane = %builder.label, "cannot read task deliveries: {e}");
                complete = false;
                continue;
            }
        };
        for hgl_ai_bus::BuildDelivery {
            seq,
            job,
            dispatched_at: stamp,
            sender,
            ..
        } in jobs
        {
            deliveries
                .entry(job.id.clone())
                .or_default()
                .push(Delivery {
                    builder,
                    seq,
                    job,
                    stamp,
                    sender,
                });
        }
    }
    let entry = bus.state_get(KEY).await?;
    let mut observed: BTreeMap<String, Observed> = match &entry {
        Some(e) => serde_json::from_str(&e.value)
            .map_err(|_| crate::Error::Invalid("invalid observed task heads".into()))?,
        None => BTreeMap::new(),
    };
    // A heartbeat gap or an interrupted reoffer can hide every delivery.
    // Keep the evidence until the run settles or a never-claimed envelope
    // has left the stream. A committed move already has a queued run.
    if complete && observed.keys().any(|id| !deliveries.contains_key(id)) {
        let (_, first, last) = bus.notes_window().await?;
        let mut settled = Vec::new();
        for (id, seen) in &mut observed {
            if deliveries.contains_key(id) {
                continue;
            }
            if seen.seq == 0 {
                seen.seq = last;
            }
            match store::run_get(bus, id).await {
                Ok(Some(run)) if run.status.is_final() => settled.push(id.clone()),
                Ok(None) if seen.seq < first => settled.push(id.clone()),
                Err(e) => tracing::warn!(id, "cannot check missing task run: {e}"),
                _ => {}
            }
        }
        for id in settled {
            observed.remove(&id);
        }
    }
    let mut stops = Vec::new();
    for (id, mut jobs) in deliveries {
        // A move leaves old envelopes in the scan window. They cannot
        // claim the run, even when the destination is the original lane.
        if jobs.len() > 1 {
            match bus.build_movement(&id).await {
                Ok(Some(m)) => jobs.retain(|d| m.owns_delivery(&d.job, &d.builder.label, d.seq)),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(id, "cannot confirm task movement: {e}");
                    continue;
                }
            }
        }
        let unique = complete && jobs.len() == 1;
        for mut delivery in jobs {
            let job = &delivery.job;
            if job.measurement || job.notify.is_none() || job.verdict.is_some() {
                continue;
            }
            delivery.sender = match delivery.submitter(bus, &s.coord_seat).await {
                Ok(Some(sender)) => sender,
                Ok(None) => continue,
                Err(e) => {
                    tracing::warn!(id, "cannot confirm task submitter: {e}");
                    continue;
                }
            };
            let Some(branch) = task_branch(job, &delivery.sender, &trees) else {
                continue;
            };
            let mut matches = pulls
                .iter()
                .filter(|p| !p.cross_repository && p.row.repo == job.repo && p.branch == branch);
            let Some(pull) = matches.next() else { continue };
            if matches.next().is_some() || check_head(&pull.row.head).is_err() {
                continue;
            }
            let (run, revision) = match store::run_revision(bus, &id).await {
                Ok(Some((run, revision))) => (Some(run), revision),
                Ok(None) => (None, 0),
                Err(e) => {
                    tracing::warn!(id, "cannot read task run: {e}");
                    continue;
                }
            };
            if run.as_ref().is_some_and(|r| {
                !matches!(r.status, BuildStatus::Queued | BuildStatus::Running)
                    || store::cancelling(r)
                    || !matches_run(job, &delivery.builder.label, r)
            }) || run.is_none() && bus.build_revision(&run_key(&id)).await? != 0
            {
                continue;
            }
            let binding = Binding {
                repo: job.repo.clone(),
                pr: pull.row.number,
                branch: branch.into(),
                head: job.head.clone(),
                sender: delivery.sender.clone(),
                issue: job.issue,
            };
            if pull.row.head == job.head {
                observed.insert(
                    id.clone(),
                    Observed {
                        binding,
                        seq: delivery.seq,
                    },
                );
                continue;
            }
            if observed.get(&id).map(|o| &o.binding) != Some(&binding) {
                continue;
            }
            stops.push((delivery, pull, revision, unique));
        }
    }
    // A forge hold during confirmation must not lose this round's evidence.
    let value = serde_json::to_string(&observed).expect("task heads encode");
    if entry
        .as_ref()
        .map_or(!observed.is_empty(), |e| e.value != value)
    {
        bus.state_update(KEY, &value, entry.map_or(0, |e| e.revision))
            .await?;
    }
    for (delivery, pull, revision, unique) in stops {
        let job = &delivery.job;
        let id = &job.id;
        Guard::new(Some(bus), None)
            .check_hold("check superseded task build")
            .await?;
        let forge = forge_for(&job.repo)?;
        let current = match forge.fetch_pr(&job.repo, pull.row.number).await {
            Ok(p) => p,
            Err(e @ crate::Error::RateLimited(_)) => return Err(e),
            Err(e) => {
                tracing::info!(id, "cannot confirm task PR head: {e}");
                continue;
            }
        };
        if current.merged
            || current.state != "open"
            || current.head != pull.row.head
            || current.branch != pull.branch
            || !current.head_is_on(&s.full(&job.repo))
        {
            continue;
        }
        if let Err(e) = delivery.stop(bus, pull, revision, unique).await {
            tracing::info!(id, "superseded task build not cancelled: {e}");
        }
    }
    Ok(())
}
