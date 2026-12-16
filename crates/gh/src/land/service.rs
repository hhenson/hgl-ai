//! Ordinary Land asks trigger the delegated operation. The separate owner
//! request pins its inputs. Neither path can supply a gate verdict.
use super::*;
use crate::exec::GhCli;
use crate::progress::SubmissionId;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use hgl_ai_bus::upgrade;
use queue::LandAsk;
use record::{Record, State};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

mod record;

// One slot per repository in each store. Put the identity in the subject
// itself so replacement between the last read and the CAS cannot redirect
// a displaced worker's stop to a new attempt at the same revision.
pub(crate) fn submission_key(repo: &str, store: i128) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use hgl_ai_proto::{LANDER_SUBMISSION_PREFIX, check_state_key};

    // Keep existing slots readable across restart. The prefix leaves 27
    // characters for a single token, distinct from the dotted suffix.
    let key = format!("{LANDER_SUBMISSION_PREFIX}{store}.{repo}");
    if check_state_key(&key).is_ok() {
        return key;
    }
    let digest = Sha256::digest(key.as_bytes());
    let token = URL_SAFE_NO_PAD.encode(&digest[..20]);
    format!("{LANDER_SUBMISSION_PREFIX}{token}")
}

#[test]
fn submission_slots_bind_the_whole_repository_and_store_within_the_state_limit() {
    use hgl_ai_proto::{LANDER_SUBMISSION_PREFIX, check_state_key};

    let store = 1_800_000_000_000_000_000;
    let boundary = submission_key("app_std", store);
    assert_eq!(
        boundary,
        format!("{LANDER_SUBMISSION_PREFIX}{store}.app_std")
    );
    assert_eq!(boundary.len(), 64);
    let repo = "a".repeat(64);
    let keys = [
        boundary,
        submission_key("app_spec", store),
        submission_key("app-compiler", store),
        submission_key("app-compiler", store + 1),
        submission_key(&repo, i128::MAX),
        submission_key(&format!("{repo}b"), i128::MAX),
    ];
    for key in &keys {
        check_state_key(key).unwrap();
        assert!(key.starts_with(LANDER_SUBMISSION_PREFIX));
    }
    assert_eq!(keys.iter().collect::<BTreeSet<_>>().len(), keys.len());
}

pub(crate) async fn arm_submission(bus: &Bus, lock: &LandLock, repo: &str) -> Result<SubmissionId> {
    let store = bus.state_identity().await?;
    let revision = lock
        .write_under_fence_seq(bus, &submission_key(repo, store), "pending")
        .await?;
    if bus.state_identity().await? != store {
        return Err(Error::LeaseLost(
            "state store replaced during landing dispatch".into(),
        ));
    }
    Ok(SubmissionId { store, revision })
}

pub(crate) async fn stopped_submission(bus: &Bus, repo: &str, id: SubmissionId) -> Result<()> {
    bus.state_update(
        &submission_key(repo, id.store),
        &format!("stopped {}", id.revision),
        id.revision,
    )
    .await?;
    Ok(())
}

async fn stopped(bus: &Bus, repo: &str, stage: &progress::Staged) -> Result<bool> {
    if let Some(id) = stage.submission_id
        && !stage.pushed()
        && bus
            .state_get(&submission_key(repo, id.store))
            .await?
            .is_some_and(|e| e.value == format!("stopped {}", id.revision))
    {
        return Ok(bus.state_identity().await? == id.store);
    }
    Ok(false)
}

/// The gate may rely on item 6 only at the checked pair on Forgejo.
/// Revalidate the trigger after staging, just before committing to dispatch.
#[derive(Debug, Clone, Copy)]
pub struct CheckedAsk {
    pub(super) owner_review: Option<[u8; 32]>,
    pub(super) owner: Option<(u64, [u8; 40])>,
    head: [u8; 40],
    main: [u8; 40],
    stream: i128,
    pub(super) seq: u64,
}

impl CheckedAsk {
    pub(crate) fn expected_tree(&self) -> Option<&str> {
        self.owner
            .as_ref()
            .map(|(_, tree)| std::str::from_utf8(tree).expect("validated SHA"))
    }

    pub(crate) fn key(self) -> String {
        record::key(&self.stream.to_string(), self.seq)
    }

    pub(crate) fn git_clean(self, head: &str, main: &str) -> bool {
        self.head == head.as_bytes() && self.main == main.as_bytes()
    }

    /// Return the Notes position covered by this replay for the final dispatch check.
    pub(super) async fn confirm(
        self,
        s: &Settings,
        bus: &Bus,
        repo: &str,
        pr: u64,
        head: &str,
        main: &str,
    ) -> Result<((String, u64), Option<Box<owner::Authority>>)> {
        let stream = self.stream.to_string();
        let mut history = queue::History::from_ask(stream.clone(), self.seq);
        let view = if self.owner.is_some() {
            history.service_view(bus, s).await?
        } else {
            history.refresh(bus, s).await?
        };
        let ask = view
            .asks
            .into_iter()
            .find(|a| a.seq == self.seq && a.repo == repo && a.pr == pr && a.head == head)
            .ok_or_else(|| Error::LandingStopped("Land ask withdrawn".into()))?;
        if self.head != head.as_bytes()
            || self.main != main.as_bytes()
            || !view.caught_up
            || view.stream != stream
            || ask
                .owner
                .as_ref()
                .map(|a| (a.registration, a.work.target.tree.as_str()))
                != self
                    .owner
                    .map(|(seq, _)| (seq, self.expected_tree().expect("owner tree")))
            || ask
                .owner
                .as_ref()
                .is_some_and(|a| a.work.target.main != main)
        {
            return Err(Error::LandingStopped("Land ask changed".into()));
        }
        Ok((history.position(), ask.owner))
    }
}

pub const MAX_HELPER_TIME: Duration = Duration::from_secs(18 * 60);

/// Only the Git writer conditions the main update on the reviewed base.
/// Reject GitHub before it can create an approval.
pub fn check_provider(s: &Settings, repo: &str) -> Result<()> {
    if s.github_serves(repo) {
        return Err(crate::invalid(
            "land serve cannot pin the merge base on GitHub",
        ));
    }
    Ok(())
}

pub fn serves(s: &Settings, repo: &str) -> bool {
    s.repos.iter().any(|r| r == repo) && s.gates.get(repo).is_some_and(|g| g.lander_serves)
}

/// Read-only handoff to a runner that cannot resume this journal. The
/// caller has stopped all runners. A lease can be free between retries,
/// even after the ask has been withdrawn or a landed note has closed it.
pub async fn recovery_pending(bus: &Bus, settings: &Settings, repo: &str) -> Result<bool> {
    if !bus.landing_prs(repo).await?.is_empty() {
        return Ok(true);
    }
    let mut finished = BTreeMap::new();
    for (key, _, value) in bus.landing_records().await? {
        let record = Record::decode(&key, &value)?;
        if record.repo == repo && record.outstanding() {
            return Ok(true);
        }
        if record.repo == repo && record.owner.is_some() && record.done() {
            finished.insert(key, record);
        }
    }
    // An unprocessed ask has no record. Refused and waiting asks can
    // become eligible without another note. Require explicit withdrawal
    // even if a forge read would hide an ask from `land pending`.
    let mut history = queue::History::default();
    let view = history.service_view(bus, settings).await?;
    if !view.caught_up || bus.notes_tail().await? != history.position() {
        return Err(crate::invalid("Land ask history changed during handover"));
    }
    Ok(view.asks.iter().any(|ask| {
        ask.repo == repo
            && !finished
                .get(&record::key(&ask.stream, ask.seq))
                .is_some_and(|r| r.matches(ask))
    }))
}

type Errors = BTreeSet<&'static str>;
type Work = Vec<(Record, Option<LandAsk>)>;
type Batches = BTreeMap<String, Work>;

pub struct Service<'a> {
    s: &'a Settings,
    bus: &'a Bus,
    clients: BTreeMap<String, GhCli>,
    digest: String,
    targets: BTreeMap<String, String>,
    mirrors: BTreeMap<String, String>,
    invocation: Option<String>,
}

impl<'a> Service<'a> {
    pub fn new(s: &'a Settings, bus: &'a Bus, clients: BTreeMap<String, GhCli>) -> Result<Self> {
        let mut targets = BTreeMap::new();
        let mut mirrors = BTreeMap::new();
        for repo in s.lander_repos()? {
            check_provider(s, repo)?;
            targets.insert(repo.to_owned(), s.resolved_repo(repo).landing_route());
            let mirror = s
                .landing_mirror_digest(repo)
                .ok_or_else(|| crate::invalid(format!("missing staging mirror for {repo}")))?;
            mirrors.insert(repo.to_owned(), mirror);
        }
        let tables = serde_json::to_vec(&s.gates).map_err(|_| crate::invalid("gate tables"))?;
        Ok(Self {
            s,
            bus,
            clients,
            digest: hex::encode(Sha256::digest(tables)),
            targets,
            mirrors,
            invocation: std::env::var("INVOCATION_ID").ok(),
        })
    }

    pub async fn run(&mut self) -> Result<()> {
        let result = self.watch().await;
        if result.is_err() {
            // A failed subscription may still leave the state bucket writable.
            self.heartbeat(Utc::now(), BTreeSet::from(["hub"])).await?;
        }
        result
    }

    async fn watch(&mut self) -> Result<()> {
        let mut changes = self
            .bus
            .landing_changes(&self.s.review_inboxes())
            .await?
            .ready_chunks(256);
        let mut beat = tokio::time::interval(Duration::from_secs(60));
        beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut history = queue::History::default();
        let mut running = BTreeSet::<String>::new();
        let mut jobs = futures::stream::FuturesUnordered::<
            futures::future::LocalBoxFuture<'_, (String, Errors)>,
        >::new();
        let mut pending = Batches::new();
        let mut failures = BTreeMap::<String, Errors>::new();
        let mut errors = Errors::new();
        // Keep the lease tracker and upgrade guards in this task. Each
        // repository has one ordered pass and at most one newer snapshot.
        loop {
            tokio::select! {
                _ = beat.tick() => {}
                event = changes.next() => {
                    if let Err(e) = check_watch(event) {
                        while jobs.next().await.is_some() {}
                        return Err(e);
                    }
                }
                Some((repo, outcome)) = jobs.next(), if !jobs.is_empty() => {
                    running.remove(&repo);
                    failures.insert(repo.clone(), outcome);
                    if let Some(batch) = pending.remove(&repo) {
                        running.insert(repo.clone());
                        jobs.push(Box::pin(self.process(repo, batch, &Utc::now)));
                    }
                    let all = errors.iter().chain(failures.values().flatten()).copied().collect();
                    self.heartbeat(Utc::now(), all).await?;
                    continue;
                }
            }
            errors.clear();
            let snapshot = self.snapshot(&mut history, Utc::now(), &mut errors).await;
            failures.retain(|repo, _| running.contains(repo) || snapshot.contains_key(repo));
            pending.clear();
            for (repo, batch) in snapshot {
                if running.insert(repo.clone()) {
                    jobs.push(Box::pin(self.process(repo, batch, &Utc::now)));
                } else {
                    pending.insert(repo, batch);
                }
            }
            let all = errors
                .iter()
                .chain(failures.values().flatten())
                .copied()
                .collect();
            self.heartbeat(Utc::now(), all).await?;
        }
    }

    #[cfg(all(test, feature = "integration-tests"))]
    pub(crate) async fn round(&mut self, now: impl Fn() -> DateTime<Utc> + Sync) -> Result<()> {
        let mut errors = Errors::new();
        let mut history = queue::History::default();
        for (repo, batch) in self.snapshot(&mut history, now(), &mut errors).await {
            errors.extend(self.process(repo, batch, &now).await.1);
        }
        self.heartbeat(now(), errors).await
    }

    async fn heartbeat(&self, now: DateTime<Utc>, errors: BTreeSet<&'static str>) -> Result<()> {
        let heartbeat = serde_json::json!({
            "process": std::process::id(), "version": env!("CARGO_PKG_VERSION"),
            "running_commit": upgrade::BUILD_COMMIT,
            "invocation": self.invocation, "targets": self.targets, "mirrors": self.mirrors,
            "last_round": now, "gate_digest": self.digest, "errors": errors,
        });
        self.bus
            .state_put(hgl_ai_proto::LANDER_HEARTBEAT, &heartbeat.to_string())
            .await?;
        Ok(())
    }

    async fn snapshot(
        &self,
        history: &mut queue::History,
        now: DateTime<Utc>,
        errors: &mut Errors,
    ) -> Batches {
        let mut batches = Batches::new();
        let Ok(view) = Box::pin(history.service_view(self.bus, self.s)).await else {
            errors.insert("fold");
            return batches;
        };
        if !view.caught_up {
            errors.insert("fold changed");
            return batches;
        }
        let Ok(records) = self.bus.landing_records().await else {
            errors.insert("hub");
            return batches;
        };
        // A stream replacement between the fold and the KV snapshot could
        // otherwise make the new stream's records look expired.
        if !matches!(self.bus.notes_tail().await, Ok((stream, _)) if stream == view.stream) {
            errors.insert("fold");
            return batches;
        }
        let mut saved = BTreeMap::new();
        for (key, rev, value) in records {
            let Ok(r) = Record::decode(&key, &value) else {
                errors.insert("lander records");
                continue;
            };
            // Preserve the owner's authorization and outcome past Notes retention.
            if r.owner.is_none()
                && (r.stream != view.stream || r.seq < view.first)
                && !r.outstanding()
            {
                // Delete only the inactive revision in this snapshot.
                if self.bus.retire_landing_record(&key, rev).await.is_err() {
                    errors.insert("hub");
                }
            } else if serves(self.s, &r.repo) {
                saved.insert(key, r);
            }
        }
        // Confirm uncached asks oldest first, after any interrupted landings.
        let mut open = Vec::new();
        for ask in view.asks {
            if !serves(self.s, &ask.repo) {
                continue;
            }
            let r = Record::new(&ask, now);
            if saved
                .remove(&r.key())
                .is_some_and(|old| old.matches(&ask) && old.done() && !old.outstanding())
            {
                continue;
            }
            open.push((r, Some(ask)));
        }
        let recovery = saved
            .into_values()
            .filter(Record::outstanding)
            .map(|r| (r, None));
        for (r, ask) in recovery.chain(open) {
            batches.entry(r.repo.clone()).or_default().push((r, ask));
        }
        batches
    }

    async fn process(&self, repo: String, batch: Work, now: Clock<'_>) -> (String, Errors) {
        let mut errors = Errors::new();
        let Some(gh) = self.clients.get(&repo) else {
            return (repo, Errors::from(["configuration"]));
        };
        for (mut r, ask) in batch {
            let _unit = upgrade::work().unit().await;
            let mut pass = Attempt {
                gh,
                errors: &mut errors,
                s: self.s,
                bus: self.bus,
                now,
            };
            if let Err(e) = Box::pin(pass.run(&mut r, ask.as_ref())).await {
                let source = match e {
                    Error::Bus(_) => "hub",
                    Error::Held { .. } | Error::LeaseLost(_) | Error::Locked(_) => continue,
                    _ if r.owed => "lander notice",
                    _ => "forge",
                };
                errors.insert(source);
                if source == "forge" && !r.done() && r.state != State::Partial {
                    r.state = State::Waiting;
                    r.reason = "forge unavailable".into();
                    r.last_check = now();
                    if r.save(self.bus).await.is_err() {
                        errors.insert("hub");
                    }
                }
                tracing::warn!(repo = %r.repo, pr = r.pr, source, "landing deferred");
            }
        }
        (repo, errors)
    }
}

fn check_watch(event: Option<Vec<hgl_ai_bus::Result<()>>>) -> Result<()> {
    for change in event.ok_or_else(|| crate::invalid("landing watch ended"))? {
        change?;
    }
    Ok(())
}

// A repository pass and even a single landing can outlast the partial alert interval.
type Clock<'a> = &'a (dyn Fn() -> DateTime<Utc> + Sync);

struct Attempt<'a> {
    errors: &'a mut BTreeSet<&'static str>,
    gh: &'a GhCli,
    s: &'a Settings,
    bus: &'a Bus,
    now: Clock<'a>,
}

enum Preflight {
    Eligible(Option<[u8; 32]>),
    Acknowledged,
    Deferred,
}

impl Attempt<'_> {
    async fn run(&mut self, r: &mut Record, ask: Option<&LandAsk>) -> Result<()> {
        let (s, bus, now) = (self.s, self.bus, self.now);
        r.reload(bus).await?;
        r.notify(s, bus, now()).await?;
        if r.repair_move {
            let who = holder(s, &format!("land serve {}#{}", r.repo, r.pr));
            let lock = LandLock::acquire(bus, &r.repo, &who, Duration::ZERO).await?;
            let result = Box::pin(self.repair_move(r, &lock)).await;
            lock.release().await;
            return result;
        }
        if r.done() {
            return Ok(());
        }
        if ask.is_none() && !r.active {
            return Ok(());
        }
        if crate::guard::hold_now(bus).await?.is_some() {
            return r.finish(s, bus, now(), State::Waiting, "forge hold").await;
        }
        let open = if let Some(ask) = ask {
            queue::confirm(bus, ask, &mut |repo| {
                landing_forge(self.gh, s, repo, Some(bus)).map_err(Box::new)
            })
            .await?
        } else {
            false
        };
        if !open && !r.active {
            return r
                .finish(s, bus, now(), State::Closed, "closed or moved")
                .await;
        }
        let who = holder(s, &format!("land serve {}#{}", r.repo, r.pr));
        let lock = match LandLock::acquire(bus, &r.repo, &who, Duration::ZERO).await {
            Ok(lock) => lock,
            Err(Error::Locked(_)) if !r.active => {
                return r
                    .finish(s, bus, now(), State::Waiting, "landing lock held")
                    .await;
            }
            Err(e) => return Err(e),
        };
        let mut lease = Some(lock);
        let result = match Box::pin(self.locked(r, ask.filter(|_| open), &mut lease)).await {
            Err(Error::LandingHeadMoved(reason)) => {
                r.repair_move = !matches!(
                    progress::read(bus, &r.repo, r.pr).await,
                    Ok(Some(p)) if p.head_moved.is_some() && p.verified_closure().is_some()
                );
                r.finish(s, bus, now(), State::HeadMoved, &reason).await
            }
            result => result,
        };
        if let Some(lock) = lease {
            lock.release().await;
        }
        result
    }

    // The provider verified replication before returning HeadMoved. If only
    // the ask CAS succeeded, finish the same checkpoint without a new mark,
    // or another notice, even when the PR has changed again.
    async fn repair_move(&self, r: &mut Record, lock: &LandLock) -> Result<()> {
        use forge::LandingJournal;
        let bus = self.bus;
        r.reload(bus).await?;
        if !r.repair_move || r.state != State::HeadMoved {
            return Ok(());
        }
        let key = r.key();
        let p = progress::read(bus, &r.repo, r.pr)
            .await?
            .filter(|p| p.head == r.head && p.service_ask.as_ref() == Some(&key))
            .ok_or_else(|| crate::invalid("missing head move dispatch owner"))?;
        if p.pending_dispatch() {
            let staged = p
                .staged
                .filter(|s| r.main.as_deref() == Some(s.ask_main()))
                .ok_or_else(|| crate::invalid("missing head move dispatch identity"))?;
            let target = forge::LandingTarget::new(self.s, &r.repo, r.pr, &r.head)?;
            Journal {
                bus,
                lock,
                ask: &key,
                primary: &Default::default(),
                recovery: None,
            }
            .record(
                &target,
                &staged.merge,
                &forge::LandingCheckpoint::HeadMoved(r.reason.clone()),
            )
            .await?;
        } else if p.verified_closure().is_none() || !p.head_moved.is_some_and(|m| m.ask == key) {
            return Err(crate::invalid("missing head move checkpoint"));
        }
        r.repair_move = false;
        r.save(bus).await
    }

    // Keep the report future out of the dispatch stack. The read must use
    // the same guard and the same pull for acknowledgement and eligibility.
    async fn fresh_preflight(
        &mut self,
        forge: &impl Forge,
        r: &mut Record,
        trigger: &LandAsk,
        resume: bool,
    ) -> Result<Preflight> {
        let (s, bus, now) = (self.s, self.bus, self.now);
        let pull = forge.land_pull(&r.repo, r.pr).await?;
        // A late acknowledgement must not become an item 1 refusal and
        // discard the outstanding journal.
        if resume && pull.merged && pull.base == "main" && pull.head == r.head {
            return Ok(Preflight::Acknowledged);
        }
        let (report, unread) = Box::pin(check::read_report(
            forge,
            s,
            bus,
            &r.repo,
            r.pr,
            Some(&r.head),
            Some((trigger, pull)),
        ))
        .await?;
        if let Some(source) = unread {
            self.errors.insert(source);
            // An active ask's base identifies the staged merge on restart.
            if !r.active {
                r.main = report.main;
            }
            r.finish(s, bus, now(), State::Waiting, source).await?;
            return Ok(Preflight::Deferred);
        }
        r.main = report.main.clone();
        if let Some((state, why)) = deferral(&report) {
            let state = if trigger.owner.is_some() {
                State::Refused
            } else {
                state
            };
            r.finish(s, bus, now(), state, &why).await?;
            return Ok(Preflight::Deferred);
        }
        Ok(Preflight::Eligible(report.owner_review))
    }

    async fn locked(
        &mut self,
        r: &mut Record,
        ask: Option<&LandAsk>,
        lease: &mut Option<LandLock>,
    ) -> Result<()> {
        let (s, bus, now) = (self.s, self.bus, self.now);
        r.reload(bus).await?;
        if r.done() {
            return Ok(());
        }
        r.notify(s, bus, now()).await?;
        let lock = lease.as_ref().expect("acquired");
        let key = r.key();
        let mut recovery = None;
        let mut ask = ask;
        let resume = if r.active
            && let Some(p) = progress::read(bus, &r.repo, r.pr).await?
            && p.head == r.head
            && p.by == Lander::Controller
            && p.service_ask.as_ref().is_none_or(|owner| owner == &key)
        {
            // The provider finished both pushes. A restart between lease
            // release and the ask checkpoint must not close this silently.
            if let Some(moved) = &p.head_moved
                && moved.ask == key
            {
                return Err(Error::LandingHeadMoved(moved.reason.clone()));
            }
            if p.merge().is_some() {
                // A stale open PR read must not start a fresh gate on a
                // recorded merge. Only the after-steps can still be owed.
                ask = None;
            } else if !p.pre_dispatch && p.service_ask.is_some() {
                if p.closed_stage.is_some() {
                    let closed = p
                        .verified_closure()
                        .ok_or_else(|| crate::invalid("invalid closed landing checkpoint"))?;
                    return self.finish_closed(r, lock, closed).await;
                }
                let staged = p
                    .staged
                    .filter(|stage| r.main.as_deref() == Some(stage.ask_main()))
                    .ok_or_else(|| crate::invalid("missing or inconsistent dispatch identity"))?;
                hgl_ai_proto::check_head(&staged.merge)?;
                hgl_ai_proto::check_head(&staged.base)?;
                if r.primary_merge
                    .as_ref()
                    .is_some_and(|sha| sha != &staged.merge)
                {
                    return Err(crate::invalid("primary checkpoint does not match dispatch"));
                }
                recovery = Some(Recovery {
                    stopped: stopped(bus, &r.repo, &staged).await?,
                    staged,
                    closed: std::sync::OnceLock::new(),
                });
            }
            true
        } else {
            false
        };
        if ask.is_none() && !resume {
            let state = if progress::landed(bus, &r.repo, r.pr, None).await? {
                State::Landed
            } else {
                State::Closed
            };
            return r
                .finish(s, bus, now(), state, "no outstanding landing")
                .await;
        }
        let primary = std::sync::OnceLock::new();
        let journal = Journal {
            bus,
            lock,
            ask: &key,
            primary: &primary,
            recovery,
        };
        let adapter = landing_forge(self.gh, s, &r.repo, Some(bus))?.with_landing_journal(&journal);
        let guard = Guard::new(Some(bus), Some(lock));
        let forge = forge::Guarded::new(&adapter, guard);
        // Finish a prior push before any fresh report. Withdrawal or a
        // changed PR removes the trigger but the original ask still owns
        // any result left on the second host.
        if resume && (ask.is_some() || journal.recovery.is_some()) {
            let target = forge::LandingTarget::new(s, &r.repo, r.pr, &r.head)?;
            let result = Box::pin(adapter.resume_landing(&target, guard)).await;
            if let Some(merge) = primary.get() {
                r.primary_merge = Some(merge.clone());
            }
            match result {
                Ok(true) => ask = None,
                Ok(false) => {
                    if let Some(recovery) = &journal.recovery {
                        if let Some(closed) = recovery.closed.get() {
                            return self.finish_closed(r, lock, closed).await;
                        }
                        // A later stale view cannot undo a confirmed push,
                        // whether dispatched here or adopted from direct Land.
                        if recovery.staged.pushed() || r.primary_merge.is_some() {
                            return r
                                .finish(
                                    s,
                                    bus,
                                    now(),
                                    State::Partial,
                                    "awaiting confirmation of the primary push",
                                )
                                .await;
                        }
                        // Both mains exclude this commit. Retire only this
                        // dispatch, before asking for a verdict on a new base.
                        intent::change(bus, lock, &r.repo, r.pr, &intent::Change::Delete).await?;
                        r.staging_only();
                        if ask.is_none() {
                            return r.finish(s, bus, now(), State::Closed, "staged only").await;
                        }
                    }
                }
                Err(Error::LandingIncomplete(_)) => {
                    return r
                        .finish(
                            s,
                            bus,
                            now(),
                            State::Partial,
                            "forge acknowledgement incomplete",
                        )
                        .await;
                }
                Err(e) => return Err(e),
            }
        }
        let mut owner_review = None;
        if let Some(trigger) = ask {
            match Box::pin(self.fresh_preflight(&forge, r, trigger, resume)).await? {
                Preflight::Eligible(review) => owner_review = review,
                Preflight::Acknowledged => ask = None,
                Preflight::Deferred => return Ok(()),
            }
        }
        let main = forge.landing_main_head(&r.repo).await?;
        hgl_ai_proto::check_head(&main)?;
        if ask.is_some() && r.main.as_deref() != Some(&main) {
            return r.finish(s, bus, now(), State::Waiting, "main moved").await;
        }
        // The work snapshot can predate another process's push. Check under
        // the repository lease, before the gate can retire an older intent
        // or the provider can replace its stage. Recovery itself must run.
        if ask.is_some()
            && let Some(pr) = outstanding_dispatch(bus, &r.repo, &key).await?
        {
            return r
                .finish(
                    s,
                    bus,
                    now(),
                    State::Waiting,
                    &format!("awaiting reconciliation of #{pr}"),
                )
                .await;
        }
        // Save before entry. Recovery may finish a prior merge, but an open
        // branch still has to pass the same report and the fresh ask check.
        // Starting a retry is not a new verdict. Keep the previous refusal
        // and its clock until the delegated gate actually decides.
        if r.state == State::Waiting {
            r.reason = "landing in progress".into();
        }
        r.active = true;
        r.last_check = now();
        r.save(bus).await?;
        let checked_ask = if ask.is_some() {
            Some(CheckedAsk {
                owner_review,
                owner: r.owner.as_ref().map(|a| {
                    (
                        a.registration,
                        a.work
                            .target
                            .tree
                            .as_bytes()
                            .try_into()
                            .expect("validated tree"),
                    )
                }),
                head: r.head.as_bytes().try_into().expect("validated SHA"),
                main: main.as_bytes().try_into().expect("validated SHA"),
                stream: r
                    .stream
                    .parse()
                    .map_err(|_| crate::invalid("invalid notes stream"))?,
                seq: r.seq,
            })
        } else {
            None
        };
        let front = Current {
            s,
            bus,
            repo: &r.repo,
            pr: r.pr,
            key: &key,
            primary: &primary,
            checked_ask,
        };
        let opts = LandOpts {
            closes: r.owner.as_ref().map(|a| a.work.target.task),
            gate: Opts {
                pinned_main: Some(main.as_bytes().try_into().expect("validated SHA")),
                checked_ask,
                no_update: true,
                merge_until: Some(
                    tokio::time::Instant::now() + MAX_HELPER_TIME - Duration::from_secs(1),
                ),
                ..Default::default()
            },
            lock_wait: Duration::ZERO,
            ..Default::default()
        };
        let result = Box::pin(land_acquired(
            self.gh,
            s,
            bus,
            &r.repo,
            r.pr,
            &r.head,
            &opts,
            lease.take().expect("acquired"),
            Some(&front),
        ))
        .await;
        if let Some(merge) = primary.into_inner() {
            r.primary_merge = Some(merge);
        }
        let (state, reason) = match result {
            Ok(l) if l.outcome.is_landed() => (State::Landed, "landed"),
            Ok(l)
                if l.outcome.kind() == Kind::Blocked
                    && progress::read(bus, &r.repo, r.pr).await?.is_some_and(|p| {
                        p.head == r.head
                            && p.service_ask.as_deref() == Some(&key)
                            && p.merge().is_some()
                    }) =>
            {
                (
                    State::Partial,
                    "verified merge awaiting consistent forge read",
                )
            }
            Ok(l) if l.outcome.kind() == Kind::Partial => {
                (State::Partial, "after-steps incomplete")
            }
            Err(Error::LandingIncomplete(_)) => {
                (State::Partial, "forge acknowledgement incomplete")
            }
            Err(Error::LandingStopped(reason)) => {
                return r.finish(s, bus, now(), State::Waiting, &reason).await;
            }
            Err(e) => return Err(e),
            Ok(l) if matches!(l.outcome.kind(), Kind::Wait | Kind::Hold | Kind::Behind) => {
                return r
                    .finish(s, bus, now(), State::Waiting, &l.outcome.line)
                    .await;
            }
            Ok(_) if ask.is_none() => (State::Closed, "no longer open"),
            Ok(l) => {
                return r
                    .finish(s, bus, now(), State::Refused, &l.outcome.line)
                    .await;
            }
        };
        r.finish(s, bus, now(), state, reason).await
    }

    async fn finish_closed(
        &self,
        r: &mut Record,
        lock: &LandLock,
        closed: &progress::ClosedStage,
    ) -> Result<()> {
        hgl_ai_proto::check_head(&closed.merge)?;
        lock.confirm("checkpointing the closed Land ask").await?;
        let cause = if closed.retargeted {
            "retargeted unmerged"
        } else {
            "closed unmerged"
        };
        let reason = format!("{cause} after both mains reached {}", closed.merge);
        // Keep the per-PR push identity across the ask CAS and eventual
        // ask expiry. A matching acknowledgement replaces it with the merge
        // record, then landed.log protects the SHA after that record retires.
        r.finish(self.s, self.bus, (self.now)(), State::Closed, &reason)
            .await
    }
}

async fn outstanding_dispatch(bus: &Bus, repo: &str, key: &str) -> Result<Option<u64>> {
    for pr in bus.landing_prs(repo).await? {
        let Some(p) = progress::read(bus, repo, pr).await? else {
            continue;
        };
        let Some(owner) = &p.service_ask else {
            continue;
        };
        if owner == key || p.pre_dispatch || p.merge().is_some() {
            continue;
        }
        if dispatch_active(bus, repo, pr, &p.head, owner).await? {
            return Ok(Some(pr));
        }
    }
    Ok(None)
}

/// Active asks survive withdrawal and expiry. Only a finished ask can
/// disappear when its Notes window expires.
pub(crate) async fn dispatch_active(
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
    owner: &str,
) -> Result<bool> {
    Ok(dispatch_owner(bus, repo, pr, head, owner)
        .await?
        .is_some_and(|r| r.active || r.repair_move))
}

async fn dispatch_owner(
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
    owner: &str,
) -> Result<Option<Record>> {
    if !owner.starts_with(hgl_ai_proto::LANDER_ASK_PREFIX) {
        return Err(crate::invalid("invalid dispatch owner key"));
    }
    let Some(entry) = bus.state_get(owner).await? else {
        return Ok(None);
    };
    let prior: Record =
        serde_json::from_str(&entry.value).map_err(|_| crate::invalid("invalid dispatch owner"))?;
    if prior.key() != owner || prior.repo != repo || prior.pr != pr || prior.head != head {
        return Err(crate::invalid("landing intent owner mismatch"));
    }
    Ok(Some(prior))
}

fn deferral(report: &check::Report) -> Option<(State, String)> {
    use check::Status;
    if report.ready_for_ask() {
        return None;
    }
    let mut waiting = "incomplete report".to_owned();
    for line in &report.lines {
        match (line.item, line.status) {
            (8, _) | (_, Status::Holds) => {}
            (5 | 9, Status::Missing) => waiting = line.text(),
            _ => return Some((State::Refused, line.text())),
        }
    }
    Some((State::Waiting, waiting))
}

/// Return a committed closure directly to the running pass. A restart
/// reads the same result from Progress instead.
pub(super) struct Recovery {
    stopped: bool,
    staged: Box<progress::Staged>,
    closed: std::sync::OnceLock<progress::ClosedStage>,
}

/// Bound to the exact service ask under the same lease as the provider write.
pub(super) struct Journal<'a> {
    pub(super) bus: &'a Bus,
    pub(super) lock: &'a LandLock,
    pub(super) ask: &'a str,
    pub(super) primary: &'a std::sync::OnceLock<String>,
    pub(super) recovery: Option<Recovery>,
}

impl forge::LandingJournal for Journal<'_> {
    fn primary_confirmed<'a>(
        &'a self,
        target: &'a forge::LandingTarget,
        merge: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            // Save the same proof with a partial ask if the journal write
            // fails. A successful journal survives loss of the ask CAS.
            #[cfg(all(test, feature = "integration-tests"))]
            check::dispatch_fixture::pause(&check::dispatch_fixture::BEFORE_PRIMARY_CONFIRMATION)
                .await;
            self.primary.get_or_init(|| merge.to_owned());
            if self.recovery.as_ref().is_some_and(|r| r.staged.pushed()) {
                return Ok(());
            }
            let (repo, pr) = (&target.repo, target.number);
            let mut p = progress::read(self.bus, repo, pr)
                .await?
                .filter(|p| {
                    p.head == target.head
                        && p.by == Lander::Controller
                        && !p.pre_dispatch
                        && p.pending_dispatch()
                        && p.service_ask.as_deref() == Some(self.ask)
                })
                .ok_or_else(|| crate::invalid("missing primary dispatch owner"))?;
            let staged = p
                .staged
                .as_mut()
                .filter(|s| s.merge == merge)
                .ok_or_else(|| crate::invalid("missing primary dispatch identity"))?;
            staged.before_push = false;
            staged.primary_confirmed = true;
            let change = intent::Change::Write(Box::new(p));
            if let Err(e) = intent::change(self.bus, self.lock, repo, pr, &change).await {
                if matches!(e, Error::LeaseLost(_)) {
                    return Err(e);
                }
                // Replication of the verified push is still owed under this lease.
                self.lock
                    .confirm("replicating after a journal error")
                    .await?;
                tracing::warn!(repo, pr, "could not journal the primary push");
            }
            Ok(())
        })
    }

    fn recovery_stage(&self) -> Option<(&str, &str)> {
        self.recovery
            .as_ref()
            .map(|r| (r.staged.base.as_str(), r.staged.merge.as_str()))
    }

    fn submission_excluded(&self) -> bool {
        self.recovery
            .as_ref()
            .is_some_and(|r| r.staged.before_push || r.stopped)
    }

    fn adopt<'a>(
        &'a self,
        target: &'a forge::LandingTarget,
        base: &'a str,
        merge: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (repo, pr) = (&target.repo, target.number);
            let main = dispatch_owner(self.bus, repo, pr, &target.head, self.ask)
                .await?
                .filter(|r| r.active && !r.done())
                .and_then(|r| r.main)
                .ok_or_else(|| crate::invalid("missing active ask for direct landing"))?;
            hgl_ai_proto::check_head(&main)?;
            let p = progress::read(self.bus, repo, pr)
                .await?
                .filter(|p| {
                    p.head == target.head
                        && p.by == Lander::Controller
                        && !p.pre_dispatch
                        && !p.sent
                        && p.merge().is_none()
                        && p.service_ask.is_none()
                        && p.staged.is_none()
                        && p.closed_stage.is_none()
                        && p.head_moved.is_none()
                })
                .ok_or_else(|| crate::invalid("missing direct landing intent"))?;
            let stage = progress::Staged {
                base: base.into(),
                merge: merge.into(),
                before_push: false,
                submission_id: None,
                primary_confirmed: true,
                adopted_on: Some(main),
            };
            let change = intent::dispatch(&p, Some((self.ask.into(), stage)));
            intent::change(self.bus, self.lock, repo, pr, &change).await
        })
    }

    fn record<'a>(
        &'a self,
        target: &'a forge::LandingTarget,
        merge: &'a str,
        outcome: &'a forge::LandingCheckpoint,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let record = match outcome {
                forge::LandingCheckpoint::Marked(pr) => {
                    // Use the shared verdict on the provider's exact read-back.
                    // A later read must agree with this SHA to run the after-steps.
                    let (verdict, _) = landing::assess_read(
                        Some(self.bus),
                        &target.repo,
                        target.number,
                        &target.head,
                        Ok((**pr).clone()),
                        landing::Put::Replicated,
                    )
                    .await;
                    let Verdict::Confirmed(m, Found::Recorded(mut p)) = verdict else {
                        return Err(crate::invalid("unconfirmed service landing"));
                    };
                    if !m.merge().eq_ignore_ascii_case(merge) || p.merge().is_some() {
                        return Err(crate::invalid("conflicting service landing"));
                    }
                    p.sent = true;
                    p.set_merged(&m);
                    Some(*p)
                }
                _ => progress::read(self.bus, &target.repo, target.number)
                    .await?
                    .filter(|p| p.merge().is_none()),
            };
            let mut p = record
                .filter(|p| {
                    p.head == target.head
                        && p.by == Lander::Controller
                        && !p.pre_dispatch
                        && p.service_ask.as_deref() == Some(self.ask)
                        && p.staged.as_ref().is_some_and(|s| s.merge == merge)
                })
                .ok_or_else(|| crate::invalid("missing matching landing intent"))?;
            let closure = match outcome {
                forge::LandingCheckpoint::Marked(_) => None,
                forge::LandingCheckpoint::HeadMoved(reason) => {
                    // The notification and the permanent proof of the old
                    // push have different lifetimes. Archive it like a closure.
                    p.closed_stage = Some(progress::ClosedStage {
                        ask: self.ask.into(),
                        merge: merge.into(),
                        retargeted: false,
                    });
                    p.head_moved = Some(Box::new(progress::HeadMoved {
                        ask: self.ask.into(),
                        reason: reason.clone(),
                    }));
                    None
                }
                forge::LandingCheckpoint::Closed { retargeted } => {
                    let recovery = self
                        .recovery
                        .as_ref()
                        .ok_or_else(|| crate::invalid("missing dispatched ask for closure"))?;
                    let closed = progress::ClosedStage {
                        ask: self.ask.into(),
                        merge: merge.into(),
                        retargeted: *retargeted,
                    };
                    p.closed_stage = Some(closed.clone());
                    Some((&recovery.closed, closed))
                }
            };
            p.pre_dispatch = false;
            p.updated_at = hgl_ai_proto::utc_now_stamp();
            intent::change(
                self.bus,
                self.lock,
                &target.repo,
                target.number,
                &intent::Change::Write(Box::new(p)),
            )
            .await?;
            if let Some((slot, closed)) = closure {
                slot.set(closed)
                    .map_err(|_| crate::invalid("duplicate landing closure"))?;
            }
            Ok(())
        })
    }
}

struct Current<'a> {
    s: &'a Settings,
    bus: &'a Bus,
    repo: &'a str,
    pr: u64,
    key: &'a str,
    primary: &'a std::sync::OnceLock<String>,
    checked_ask: Option<CheckedAsk>,
}

impl FrontCheck for Current<'_> {
    fn service_dispatch(&self) -> Option<(&str, &std::sync::OnceLock<String>)> {
        Some((self.key, self.primary))
    }

    fn current<'a>(
        &'a self,
        lock: &'a LandLock,
        pr: &'a gate::Pr,
        main: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let Some(ask) = self.checked_ask else {
                return Ok(false);
            };
            ask.confirm(self.s, self.bus, self.repo, self.pr, &pr.head, main)
                .await?;
            lock.confirm("checking the open Land ask").await?;
            Ok(true)
        })
    }
}
