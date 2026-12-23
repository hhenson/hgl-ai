//! Each repository in a scheduled slot owns one immutable pair of jobs. Commit the pair before
//! dispatch, then checkpoint each publish and each observed builder result.

use std::collections::BTreeMap;
use std::time::Duration;

use hgl_ai_build_client::{
    fleet_health::{Finding, NightlyProblem},
    request, store,
};
use hgl_ai_bus::{Bus, TickClock, TickSource, TickSubscriber, UtcClock};
use hgl_ai_proto::build::{
    BuildJob, BuildStatus, BuilderRecord, EXPLICIT_BUILD_VERSION, Platform, ReceiptCheck, Summary,
    Trigger, builder_inbox, new_build_id, reply_seat,
};
use hgl_ai_proto::timer::{SCHEDULE_NIGHTLY, ScheduleSource, TimerName};
use hgl_ai_proto::{Seat, check_head, parse_stamp};
use serde::{Deserialize, Serialize};

use crate::exec::{GhCli, GhLaunch};
use crate::forge::{self, Forge};
use crate::guard::Guard;
use crate::lock::LandLock;
use crate::tier::LANDING_REPO as REPO;
use crate::{Result, Settings, invalid};

mod issue;

const PLATFORMS: [Platform; 2] = [Platform::Linux, Platform::Macos];
const DAY: i64 = 86_400;

fn repositories(s: &Settings) -> impl Iterator<Item = &str> {
    std::iter::once(REPO)
        .chain(
            s.nightly_repos
                .iter()
                .map(String::as_str)
                .filter(|r| *r != REPO),
        )
        .filter(|repo| s.repos.iter().any(|r| r.eq_ignore_ascii_case(repo)))
}

/// The original farm schedule dates from registration. Extra repositories
/// can join later, even while an old farm job holds the health cursor back.
async fn activations(bus: &Bus, s: &Settings, now: i64) -> Result<BTreeMap<String, i64>> {
    const KEY: &str = "nightly.active";
    let (previous, revision) = match bus.build_get(KEY).await? {
        Some(entry) => (
            serde_json::from_slice::<BTreeMap<String, i64>>(&entry.value)
                .map_err(|_| invalid("invalid nightly activations"))?,
            entry.revision,
        ),
        None => (BTreeMap::new(), 0),
    };
    let active = repositories(s)
        .filter(|repo| *repo != REPO)
        .map(|repo| (repo.to_owned(), previous.get(repo).copied().unwrap_or(now)))
        .collect();
    if active != previous {
        let bytes = serde_json::to_vec(&active).expect("nightly activations encode");
        bus.build_update_revision(KEY, &bytes, revision).await?;
    }
    Ok(active)
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Batch {
    due: i64,
    head: String,
    recipe_rev: Option<u64>,
    /// A retry need only search the inbox from the reservation onwards.
    after: u64,
    requests: [Request; 2],
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Request {
    platform: Platform,
    job: BuildJob,
    inbox: Option<Seat>,
    delivery: Option<u64>,
    started_at: Option<String>,
    status: BuildStatus,
    refusal: Option<String>,
    /// The failure is on the repository's nightly issue.
    #[serde(default)]
    on_issue: bool,
}

impl Batch {
    fn key(repo: &str, due: i64) -> String {
        // Keep existing reservations across coordinator upgrades.
        if repo == REPO {
            format!("nightly.{due}")
        } else {
            format!("nightly.{repo}.{due}")
        }
    }

    async fn load(bus: &Bus, repo: &str, due: i64) -> Result<Option<(Self, u64)>> {
        let Some(entry) = bus.build_get(&Self::key(repo, due)).await? else {
            return Ok(None);
        };
        let batch: Self =
            serde_json::from_slice(&entry.value).map_err(|_| invalid("invalid nightly record"))?;
        if batch.due != due
            || batch.requests.iter().any(|r| r.job.repo != repo)
            || batch.requests.each_ref().map(|r| r.platform) != PLATFORMS
        {
            return Err(invalid("nightly record differs from its slot"));
        }
        Ok(Some((batch, entry.revision)))
    }

    async fn save(&self, bus: &Bus, revision: u64) -> Result<u64> {
        let bytes = serde_json::to_vec(self).expect("nightly batch encodes");
        Ok(bus
            .build_update_revision(
                &Self::key(&self.requests[0].job.repo, self.due),
                &bytes,
                revision,
            )
            .await?)
    }

    async fn pin(bus: &Bus, s: &Settings, repo: &str, due: i64, guard: Guard<'_>) -> Result<Self> {
        // The reviewed recipes live together, even for a target on another forge.
        let gh = GhCli::for_repo(s, REPO, GhLaunch::Unattended)?;
        let provider = forge::for_repo(&gh, s, REPO)?;
        let source = forge::Guarded::new(&provider, guard);
        let revision = source.main_head(REPO).await?;
        check_head(&revision)?;
        let head = if repo == REPO {
            revision.clone()
        } else {
            let gh = GhCli::for_repo(s, repo, GhLaunch::Unattended)?;
            let provider = forge::for_repo(&gh, s, repo)?;
            let head = forge::Guarded::new(&provider, guard)
                .main_head(repo)
                .await?;
            check_head(&head)?;
            head
        };
        let file = source
            .file_at(REPO, &format!("recipes/{repo}.toml"), &revision)
            .await?;
        let stored = store::recipe_get(bus, repo, None)
            .await
            .map_err(|_| invalid("cannot read imported nightly recipe"))?;
        let builders = request::live_builders(bus).await?;
        let recipe_rev = stored.as_ref().map(|r| r.revision);
        let recipe = stored.as_ref().filter(|r| {
            r.recipe.repo == repo
                && file
                    .as_ref()
                    .is_some_and(|f| f.content == r.text.as_bytes())
        });
        let requests = PLATFORMS.map(|platform| {
            let id = new_build_id();
            let job = BuildJob {
                v: EXPLICIT_BUILD_VERSION,
                reply_to: reply_seat(&id).expect("valid build id"),
                id,
                repo: repo.into(),
                requester: s.coord_seat.to_string(),
                head: head.clone(),
                recipe_rev,
                measurement: false,
                worktree_trigger: Some(Trigger::Nightly),
                keep_going: true,
                cold: true,
                base: None,
                issue: 0,
                steps: None,
                train_base: Vec::new(),
                verdict: None,
                full: false,
                at_ready: false,
                worktree: false,
                source: None,
                notify: None,
            };
            Request::reserve(job, platform, recipe, &builders)
        });
        Ok(Self {
            due,
            head,
            recipe_rev,
            after: bus.notes_tail().await?.1,
            requests,
        })
    }

    async fn dispatch(
        &mut self,
        bus: &Bus,
        s: &Settings,
        mut rev: u64,
        lock: &LandLock,
    ) -> Result<()> {
        for i in 0..self.requests.len() {
            let r = &self.requests[i];
            let Some(inbox) = &r.inbox else { continue };
            if r.delivery.is_some() {
                continue;
            }
            let note = request::note_to(s.coord_seat.clone(), inbox.clone(), &r.job)
                .map_err(|_| invalid("cannot encode nightly job"))?;
            r.job.check(&note).map_err(invalid)?;
            let id = format!("nightly-{}", r.job.id);
            // The broker duplicate window can expire between a send and its checkpoint.
            let seq = if let Some(saved) = bus
                .retained_note_on(&inbox.subject(), self.after + 1, &id)
                .await?
            {
                if saved.note.kind != note.kind
                    || saved.note.body != note.body
                    || saved.note.sender != note.sender
                    || r.job.check(&saved.note).is_err()
                {
                    return Err(invalid("nightly dispatch id already in use"));
                }
                saved.seq
            } else {
                lock.confirm("sending nightly job").await?;
                let ack = bus.send_with_id(&note, &id).await?;
                // IDs deduplicate across subjects. On retry, only a retained
                // copy on the reserved inbox can establish this delivery.
                if ack.duplicate || ack.seq <= self.after {
                    return Err(invalid("nightly dispatch needs reconciliation"));
                }
                ack.seq
            };
            self.requests[i].delivery = Some(seq);
            rev = self.save(bus, rev).await?;
        }
        Ok(())
    }
}

impl Request {
    fn reserve(
        job: BuildJob,
        platform: Platform,
        recipe: Option<&store::Stored>,
        builders: &[BuilderRecord],
    ) -> Self {
        let choose = || {
            let stored = recipe.ok_or("imported recipe does not match the pinned commit")?;
            let steps = stored
                .recipe
                .plan(platform, None)
                .map_err(|_| "invalid platform plan")?;
            if !steps.iter().any(|step| {
                step.on
                    .as_ref()
                    .is_none_or(|on| on.contains(&hgl_ai_build_client::StepTrigger::Nightly))
            }) {
                return Err("empty platform plan");
            }
            let needs = request::sdk_needs(&stored.recipe, platform, &job);
            request::choose_serving(builders, platform, None, None, &needs)
                .map_err(|_| "no builder has the required SDKs")?
                .map(|b| b.inbox)
                .ok_or("no eligible builder")
        };
        let (inbox, status, refusal) = match choose() {
            Ok(inbox) => (Some(inbox), BuildStatus::Queued, None),
            Err(reason) => (None, BuildStatus::NotRun, Some(reason.to_string())),
        };
        Self {
            platform,
            job,
            inbox,
            delivery: None,
            started_at: None,
            status,
            refusal,
            on_issue: false,
        }
    }

    fn matches(&self, run: &Summary) -> bool {
        run.id == self.job.id
            && run.builder_job
            && run.requester.as_ref() == Some(&self.job.requester)
            && run.platform == self.platform
            && run.repo == self.job.repo
            && run.head.as_ref() == Some(&self.job.head)
            && run.base.is_none()
            && !run.worktree
            && !run.dirty
            && run.issue.is_none()
            && (run.recipe_rev == self.job.recipe_rev
                || (run.recipe_rev.is_none()
                    && matches!(run.status, BuildStatus::NotRun | BuildStatus::Stopped)))
    }

    async fn completion(&self, bus: &Bus, seq: u64) -> Result<Option<Summary>> {
        let to = &self.job.reply_to;
        let subjects = vec![to.builder_subject(), to.build_recovery_subject()];
        let mut from = seq + 1;
        loop {
            let (replies, last) = bus
                .read_subjects_page(subjects.clone(), from, 32, None)
                .await?;
            for reply in replies {
                let ReceiptCheck::Valid(receipt) = bus
                    .resolve_build_receipt(&reply, None, Some(&self.job.id))
                    .await?
                else {
                    continue;
                };
                let run = &receipt.summary;
                if !receipt.trust.is_authenticated()
                    || !self.matches(run)
                    || !run.status.is_final()
                    || self.job.check(&reply.note).is_err()
                {
                    continue;
                }
                // The resolver also checks displaced deliveries against the fence.
                let original = builder_inbox(&run.host).ok() == self.inbox
                    && receipt.dedup_key.is_some_and(|k| k.delivery == seq);
                if !original
                    && bus
                        .build_movement(&self.job.id)
                        .await?
                        .is_none_or(|m| m.job != self.job)
                {
                    continue;
                }
                return Ok(Some(receipt.summary));
            }
            let Some(last) = last else { return Ok(None) };
            from = last + 1;
        }
    }

    /// State a failure of the farm's own nightly on its issue. `true`: done now.
    async fn state_failure(&mut self, bus: &Bus, s: &Settings, due: i64) -> Result<bool> {
        let Some(seq) = self.delivery.filter(|_| self.owes_issue()) else {
            return Ok(false);
        };
        let Some(run) = self.completion(bus, seq).await? else {
            return Ok(false);
        };
        issue::report(bus, s, &run, due).await?;
        self.on_issue = true;
        Ok(true)
    }

    fn owes_issue(&self) -> bool {
        self.job.repo == REPO && self.status == BuildStatus::Fail && !self.on_issue
    }

    // A mutable run can tell us that work started. Require a protected receipt
    // for this dispatch (or its fenced handoff) to finish the request.
    async fn refresh(&mut self, bus: &Bus) -> Result<bool> {
        let Some(seq) = self.delivery.filter(|_| !self.status.is_final()) else {
            return Ok(false);
        };
        if let Some(run) = self.completion(bus, seq).await? {
            self.started_at = parse_stamp(&run.started_at).map(|_| run.started_at);
            self.status = run.status;
            return Ok(true);
        }
        if self.started_at.is_none()
            && let Some(run) = store::run_get(bus, &self.job.id)
                .await
                .map_err(|_| invalid("reading nightly run"))?
            && self.matches(&run)
            && matches!(
                run.status,
                BuildStatus::Running | BuildStatus::Fail | BuildStatus::Pass
            )
            && parse_stamp(&run.started_at).is_some()
        {
            self.started_at = Some(run.started_at);
            self.status = BuildStatus::Running;
            return Ok(true);
        }
        Ok(false)
    }
}

pub(super) async fn watch_ticks(bus: &Bus, s: &Settings) -> Result<()> {
    // Record membership before waiting, even if the first tick never arrives.
    activations(bus, s, UtcClock.now_secs()).await?;
    if repositories(s).next().is_none() {
        std::future::pending::<()>().await;
    }
    let mut ticks = TickSubscriber::durable(bus, SCHEDULE_NIGHTLY, [SCHEDULE_NIGHTLY]).await?;
    loop {
        consume(bus, s, &mut ticks).await?;
    }
}

async fn consume(
    bus: &Bus,
    s: &Settings,
    ticks: &mut TickSubscriber<impl TickSource, impl TickClock>,
) -> Result<()> {
    let Some(tick) = ticks.next(Duration::from_secs(30)).await? else {
        return Ok(());
    };
    let _work = hgl_ai_bus::upgrade::work().unit().await;
    match round(bus, s, tick.due_secs()).await {
        Ok(()) => tick.ack().await?,
        Err(e) => {
            tracing::warn!("nightly batch: {e}");
            tick.nak(Duration::from_secs(60)).await?;
        }
    }
    Ok(())
}

async fn round(bus: &Bus, s: &Settings, at: i64) -> Result<()> {
    let Some(schedule) = bus.schedule_get(&TimerName::new(SCHEDULE_NIGHTLY)?).await? else {
        return Ok(());
    };
    // A manual fire retries the latest scheduled period, never an extra pair.
    let Some(due) = schedule
        .spec
        .schedule
        .slot_at_or_before(at)
        .filter(|d| *d > schedule.created_at && schedule.source == ScheduleSource::Config)
    else {
        return Ok(());
    };
    dispatch(bus, s, due, repositories(s)).await
}

async fn dispatch<'a>(
    bus: &Bus,
    s: &Settings,
    due: i64,
    repos: impl Iterator<Item = &'a str>,
) -> Result<()> {
    let lock = LandLock::acquire_named(bus, "lock.nightly", &s.host, Duration::ZERO).await?;
    let result = async {
        if bus
            .state_get("mode")
            .await?
            .is_some_and(|m| m.value.trim() == "drain")
        {
            return Err(invalid("nightly deferred during drain"));
        }
        // Retry a failed repository on redelivery without starving its siblings.
        let mut result = Ok(());
        for repo in repos {
            if let Err(e) = dispatch_repo(bus, s, repo, due, &lock).await {
                tracing::warn!("dispatching nightly for {repo}: {e}");
                result = Err(e);
            }
        }
        result
    }
    .await;
    lock.release().await;
    result
}

async fn dispatch_repo(
    bus: &Bus,
    s: &Settings,
    repo: &str,
    due: i64,
    lock: &LandLock,
) -> Result<()> {
    let (mut batch, revision) = match Batch::load(bus, repo, due).await? {
        Some(saved) => saved,
        None => {
            let batch = Batch::pin(bus, s, repo, due, Guard::new(Some(bus), Some(lock)))
                .await
                .map_err(crate::redacted_gh_error("pinning nightly main and recipe"))?;
            lock.confirm("reserving nightly jobs").await?;
            let rev = batch.save(bus, 0).await?;
            (batch, rev)
        }
    };
    batch.dispatch(bus, s, revision, lock).await
}

fn findings(repo: &str, due: i64, now: i64, batch: Option<&Batch>) -> Vec<Finding> {
    PLATFORMS
        .into_iter()
        .enumerate()
        .filter_map(|(i, platform)| {
            let request = batch.map(|b| &b.requests[i]);
            let problem = match request.map(|r| r.status) {
                Some(BuildStatus::Fail) => NightlyProblem::Failed,
                Some(BuildStatus::NotRun | BuildStatus::Stopped) => NightlyProblem::NotRun,
                _ if now - due < DAY => return None,
                _ if request.is_none_or(|r| r.started_at.is_none()) => NightlyProblem::MissingStart,
                Some(BuildStatus::Pass) => return None,
                _ => NightlyProblem::MissingResult,
            };
            Some(Finding::Nightly {
                repo: repo.to_owned(),
                due,
                platform,
                problem,
                head: batch.map(|b| b.head.clone()),
                build_id: request.map(|r| r.job.id.clone()),
                refusal: request.and_then(|r| r.refusal.clone()),
            })
        })
        .collect()
}

/// Use registration and slot arithmetic, never last_ran: even a wholly absent
/// batch must be noticed. Only retire old slots after their notes are durable.
pub(super) async fn health(
    bus: &Bus,
    s: &Settings,
    now: i64,
    through: i64,
    out: &mut Vec<Finding>,
) -> Result<i64> {
    let active = activations(bus, s, now).await?;
    if repositories(s).next().is_none() {
        return Ok(through);
    }
    let Some(schedule) = bus
        .schedule_get(&TimerName::new(SCHEDULE_NIGHTLY)?)
        .await?
        .filter(|st| st.source == ScheduleSource::Config)
    else {
        return Ok(through);
    };
    let mut cursor = through.max(schedule.created_at);
    let mut retire = through;
    let mut pending = false;
    while let Some(due) = schedule
        .spec
        .schedule
        .slot_after(cursor)
        .filter(|d| *d <= now)
    {
        cursor = due;
        for repo in repositories(s) {
            let expected = active.get(repo).is_none_or(|since| due >= *since);
            pending |= check_repo(bus, s, repo, due, now, expected, out).await?;
        }
        if !pending && now - due >= DAY {
            retire = due;
        }
    }
    Ok(retire)
}

async fn check_repo(
    bus: &Bus,
    s: &Settings,
    repo: &str,
    due: i64,
    now: i64,
    expected: bool,
    out: &mut Vec<Finding>,
) -> Result<bool> {
    let mut pending = false;
    let mut saved = Batch::load(bus, repo, due).await?;
    // An actual reservation remains evidence even across a disable/re-enable
    // or a manual retry of the previous period.
    if !expected && saved.is_none() {
        return Ok(false);
    }
    if let Some((batch, rev)) = &mut saved {
        // Dispatch may have stopped after the reservation, even beyond
        // the tick's freshness window. Resume only already reserved jobs.
        if now - due < DAY
            && batch
                .requests
                .iter()
                .any(|r| r.inbox.is_some() && r.delivery.is_none())
        {
            if let Err(e) = dispatch(bus, s, due, std::iter::once(repo)).await {
                tracing::warn!("resuming nightly batch: {e}");
            }
            (*batch, *rev) = Batch::load(bus, repo, due)
                .await?
                .ok_or_else(|| invalid("nightly reservation disappeared"))?;
        }
        let mut changed = false;
        for request in &mut batch.requests {
            changed |= request.refresh(bus).await?;
            // The alert goes out whether the forge answers or not; the next check tries again.
            match request.state_failure(bus, s, due).await {
                Ok(stated) => changed |= stated,
                Err(e) => tracing::warn!("stating a red nightly on its issue: {e}"),
            }
        }
        if changed {
            batch.save(bus, *rev).await?;
        }
        pending = batch
            .requests
            .iter()
            .any(|r| !r.status.is_final() || r.owes_issue())
            && now - due < hgl_ai_bus::NOTES_MAX_AGE.as_secs() as i64;
    }
    out.extend(findings(
        repo,
        due,
        now,
        saved.as_ref().map(|(batch, _)| batch),
    ));
    Ok(pending)
}

#[cfg(all(test, feature = "integration-tests"))]
#[path = "../tests/live/nightly.rs"]
mod live_tests;
