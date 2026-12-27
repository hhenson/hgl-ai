//! Release back, steps 3 to 7 of §12.6, and its recovery table (FORGE-9; #836).
//!
//! One pass takes the per-repository release lease, fences the record against a displaced
//! holder, and drives the stored attempt as far as it can go:
//!
//! - `prepared`: `R` is stored; keep it on the fork under `refs/release/<attempt>`.
//! - `checking`: push `R` to the public repository as `release/candidate-<attempt>`; judge
//!   its required jobs (FORGE-9).
//! - `promoting`: stored before the public `main` update, which is refused unless `main` is P.
//! - `confirmed`: stored once the public `main` reads R; the owed steps follow, each stored.
//! - `failed`: alert once, delete the candidate, close the attempt.
//!
//! Recovery reads the stored attempt and the public `main` (PC-10). A `main` that is neither P
//! nor R alerts and nothing is pushed or forced.

use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, TickClock, UtcClock};
use hgl_ai_config::ReleaseCheck;
use hgl_ai_proto::{Kind, Note, repo_key};
use serde::{Deserialize, Serialize};

use super::checks::{self, CheckVerdict};
use super::git::{GitEndpoint, ReleaseWorkspace};
use super::port::{BoxFuture, ReleaseForgePort};
use super::public::ReleasePublicPort;
use super::replies::{self, ReplyNext, ReplyRecord};
use super::schedule::{ScheduledPass, ScheduledTick};
use super::store::{ReleaseLease, ReleaseStore, acquire_release_lease_waiting};
use super::{
    AttemptState, ConfirmedRelease, Preparation, PrepareOpts, ReleaseAttempt, ReleaseBackRecord,
    ensure_baseline_held, prepare_release_for_pass,
};
use crate::builds::{Fleet, Verdict};
use crate::{Error, Result, Settings, invalid, short};

/// FORGE-9: after this many failed attempts within a day the repository's releases hold.
pub const MAX_FAILURES_PER_DAY: usize = 3;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const LEASE_WAIT: Duration = Duration::from_secs(5);
const ALERT_TEXT_MAX: usize = 600;

/// Check an attempt id before it names a ref (`refs/release/<id>`, `release/candidate-<id>`).
pub fn check_attempt_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('-')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(invalid("release attempt id is not a safe ref component"))
    }
}

/// The fork ref that keeps an attempt's `R` (§12.6 step 4).
pub fn fork_release_ref(attempt_id: &str) -> String {
    format!("refs/release/{attempt_id}")
}

/// Step 7's owed steps, each stored when done.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwedSteps {
    #[serde(default)]
    pub public_moved: bool,
    #[serde(default)]
    pub candidate_deleted: bool,
    #[serde(default)]
    pub replies_queued: bool,
}

/// A failed attempt counts towards FORGE-9's hold for one day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedAttempt {
    pub id: String,
    pub at: String,
    pub reason: String,
    /// An already sent conditional update can still arrive while P is current.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    promotion: Option<Box<ReleaseAttempt>>,
}

/// An alert stored before it is sent (write-ahead), with its durable identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwedAlert {
    pub id: String,
    pub key: String,
    /// The attempt the alert belongs to; `None` for a record-level alert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<String>,
    pub body: String,
    /// When the alert was first stored as owed (RFC 3339).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owed_at: Option<String>,
}

/// A confirmed version tag handed to FORGE-12 and FORGE-17 (slice 4c consumes and removes it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagHandoff {
    pub tag: String,
    pub attempt: String,
    pub fork_commit: String,
    pub release_commit: String,
}

impl TagHandoff {
    pub fn validate(&self) -> Result<()> {
        check_attempt_id(&self.attempt)?;
        hgl_ai_proto::check_head(&self.fork_commit)?;
        hgl_ai_proto::check_head(&self.release_commit)?;
        Ok(())
    }
}

/// Where alerts go (the controller). `id` is the alert's durable identity: delivering the
/// same `id` again must not raise a second alert (the hub deduplicates by message id).
pub trait ReleaseAlerts: Send + Sync {
    fn alert<'a>(&'a self, repo: &'a str, id: &'a str, body: &'a str) -> BoxFuture<'a, Result<()>>;

    /// How long the sink keeps the evidence that an identity was delivered. An owed alert
    /// older than this is never replayed under its identity (a repeat could not be told
    /// apart); it is resolved by a distinct notice that says delivery is unconfirmed.
    fn evidence_window(&self) -> Duration;
}

/// Alerts sent as notes to the controller.
pub struct BusAlerts<'a> {
    pub bus: &'a Bus,
    pub settings: &'a Settings,
}

impl ReleaseAlerts for BusAlerts<'_> {
    /// The hub keeps notes for `NOTES_MAX_AGE`; a day of margin covers a pass in progress.
    fn evidence_window(&self) -> Duration {
        hgl_ai_bus::NOTES_MAX_AGE.saturating_sub(DAY)
    }

    fn alert<'a>(&'a self, repo: &'a str, id: &'a str, body: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut note = Note::new(
                self.settings.coord_seat.clone(),
                self.settings.controller.clone(),
                Kind::Note,
                format!("[release-back] Alert: {repo}: {body}"),
            );
            note.repo = Some(repo.to_string());
            // The hub deduplicates a stable `Nats-Msg-Id` only within its window. A replay after
            // downtime first looks the identity up among the retained notes (as coord/tiers.rs).
            if self
                .bus
                .retained_note(Some(&self.settings.controller), 1, id)
                .await?
                .is_some()
            {
                return Ok(());
            }
            self.bus.send_with_id(&note, id).await?;
            Ok(())
        })
    }
}

/// Inputs of one release pass.
pub struct PassOpts<'a> {
    pub builds: &'a dyn Fleet,
    /// Sampled at the candidate push and when judging hosted results.
    pub clock: &'a dyn TickClock,
    /// A publication pass may only release its own version commit and tag.
    pub expected: Option<(&'a str, &'a str)>,
    pub prepare: PrepareOpts<'a>,
    /// FORGE-9: `[release.repos.<repo>] checks`.
    pub checks: &'a [ReleaseCheck],
    /// FORGE-11: the login whose comments carry release replies.
    pub reply_author: Option<&'a str>,
    pub holder: &'a str,
}

impl<'a> PassOpts<'a> {
    pub fn from_settings(
        settings: &'a Settings,
        bus: &'a Bus,
        prepare: PrepareOpts<'a>,
        holder: &'a str,
    ) -> Self {
        let config = settings.release_config.as_ref();
        Self {
            builds: bus,
            clock: &UtcClock,
            expected: None,
            checks: config
                .and_then(|c| c.repos.get(&hgl_ai_proto::repo_key(prepare.repo)))
                .map_or(&[], |r| &r.checks),
            reply_author: config.and_then(|c| c.reply_author.as_deref()),
            prepare,
            holder,
        }
    }
}

/// What one pass ended with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassOutcome {
    /// The attempt is confirmed and every owed step is stored.
    Released {
        attempt: String,
        release_commit: String,
    },
    /// Waiting on builds, hosted checks or a reply's time limit; run again later.
    Waiting(String),
    /// The attempt failed (FORGE-9) and is closed; the next pass starts a new one on P.
    Failed { attempt: String, reason: String },
    /// Stopped with a reason for the operator.
    Stopped(String),
    /// FORGE-9's hold: too many failed attempts within a day.
    Held(String),
    /// Nothing to release.
    Nothing(String),
}

/// Bound and clean untrusted text before it goes into an alert or an error (PC-4).
fn clean(text: &str) -> String {
    let mut out: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if out.len() > ALERT_TEXT_MAX {
        let mut cut = ALERT_TEXT_MAX;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push('…');
    }
    out
}

fn since(t: &str, now: DateTime<Utc>) -> Result<Duration> {
    Ok((now - replies::parse_time(t)?).to_std().unwrap_or_default())
}

/// The state one pass works on: the record, its revision, and the lease that fences writes.
struct Pass<'a> {
    lease: &'a ReleaseLease,
    store: &'a dyn ReleaseStore,
    alerts: &'a dyn ReleaseAlerts,
    repo: String,
    rec: ReleaseBackRecord,
    rev: u64,
    now: DateTime<Utc>,
    clock: &'a dyn TickClock,
    tick: Option<ScheduledTick<'a>>,
}

impl Pass<'_> {
    fn candidate_time(&self) -> Result<DateTime<Utc>> {
        DateTime::from_timestamp(self.clock.now_secs(), 0)
            .ok_or_else(|| invalid("invalid candidate clock"))
    }

    async fn save(&mut self, step: &str) -> Result<()> {
        self.lease.confirm(step).await?;
        // Fenced by the lease's ownership epoch (#857): a displaced holder's write is refused.
        self.rev = self
            .store
            .save_record_fenced(&self.repo, &self.rec, self.rev, self.lease)
            .await?;
        Ok(())
    }

    fn remember_tick(&mut self, attempt: Option<String>) {
        if let Some(tick) = self.tick {
            self.rec.scheduled_pass = Some(ScheduledPass::new(tick, attempt));
        }
    }

    fn attempt(&self) -> &ReleaseAttempt {
        self.rec
            .attempt
            .as_ref()
            .expect("pass works on a stored attempt")
    }

    fn attempt_mut(&mut self) -> &mut ReleaseAttempt {
        self.rec
            .attempt
            .as_mut()
            .expect("pass works on a stored attempt")
    }

    /// Also covers attempts journalled before the fleet gate was installed.
    async fn builds(&mut self, fleet: &dyn Fleet, commit: &str) -> Result<Verdict> {
        if self.attempt().builds.is_none() {
            let requests = fleet.plan(&self.repo, commit).await?;
            self.attempt_mut().builds = Some(requests);
            self.save("storing release build requests").await?;
        }
        let requests = self.attempt().builds.as_ref().expect("stored above");
        self.lease.confirm("checking release builds").await?;
        fleet.check(requests, &self.repo, commit).await
    }

    /// The durable identity of one alert: delivering it again raises no second alert.
    fn alert_id(&self, scope: &str, key: &str) -> String {
        format!("release-back.{}.{scope}.{key}", self.repo)
    }

    /// Alert once per `key` on the attempt.
    async fn alert_once(&mut self, key: &str, body: &str) -> Result<()> {
        if self.attempt().alerted.iter().any(|k| k == key) {
            return Ok(());
        }
        let attempt = self.attempt().id.clone();
        let owed = OwedAlert {
            id: self.alert_id(&attempt, key),
            key: key.to_string(),
            attempt: Some(attempt),
            body: clean(body),
            owed_at: None,
        };
        self.deliver(owed).await
    }

    /// Alert once per `key` on the record (FORGE-9's hold).
    async fn alert_record_once(&mut self, key: &str, body: &str) -> Result<()> {
        if self.rec.alerted.iter().any(|k| k == key) {
            return Ok(());
        }
        let owed = OwedAlert {
            id: self.alert_id("record", key),
            key: key.to_string(),
            attempt: None,
            body: clean(body),
            owed_at: None,
        };
        self.deliver(owed).await
    }

    /// Store the alert as owed, send it under its stable identity, then record it delivered.
    /// A stop before the send leaves it owed (sent by the next pass); a stop after the send and
    /// before the record write resends the same identity, which the sink recognises while it
    /// holds the evidence. An owed alert older than that evidence is not replayed: a distinct,
    /// labelled notice says its delivery cannot be confirmed (review 5976).
    async fn deliver(&mut self, mut owed: OwedAlert) -> Result<()> {
        match self.rec.alerts_owed.iter().find(|o| o.id == owed.id) {
            Some(stored) => owed = stored.clone(),
            None => {
                owed.owed_at = Some(self.now.to_rfc3339());
                self.rec.alerts_owed.push(owed.clone());
                self.save("storing an owed alert").await?;
            }
        }
        let outlived = match owed.owed_at.as_deref() {
            Some(t) => since(t, self.now)? >= self.alerts.evidence_window(),
            None => true,
        };
        let (id, body) = if outlived {
            (
                format!("{}.unconfirmed", owed.id),
                format!(
                    "delivery of this alert, owed since {}, cannot be confirmed: the hub no longer holds the evidence, so it may repeat an earlier note. {}",
                    owed.owed_at.as_deref().unwrap_or("an unknown time"),
                    owed.body
                ),
            )
        } else {
            (owed.id.clone(), owed.body.clone())
        };
        let repo = self.repo.clone();
        self.alerts.alert(&repo, &id, &clean(&body)).await?;
        self.rec.alerts_owed.retain(|o| o.id != owed.id);
        match (&owed.attempt, self.rec.attempt.as_mut()) {
            (Some(id), Some(a)) if *id == a.id => {
                if !a.alerted.contains(&owed.key) {
                    a.alerted.push(owed.key.clone());
                }
            }
            (Some(_), _) => {}
            (None, _) => {
                if !self.rec.alerted.contains(&owed.key) {
                    self.rec.alerted.push(owed.key.clone());
                }
            }
        }
        self.save("recording a delivered alert").await
    }

    /// Send every alert a stopped pass left owed.
    async fn flush_owed_alerts(&mut self) -> Result<()> {
        for owed in self.rec.alerts_owed.clone() {
            self.deliver(owed).await?;
        }
        Ok(())
    }

    /// Stop for a public `main` that is neither P nor R: alert once, push nothing.
    async fn foreign_main(&mut self, observed: Option<&str>) -> Result<PassOutcome> {
        let seen = observed.map_or("<absent>".to_string(), |s| short(s).to_string());
        let Some(a) = &self.rec.attempt else {
            let msg = format!(
                "public main is {seen}, outside the release record; candidate cleanup stopped"
            );
            self.alert_record_once(&format!("foreign-main:{seen}"), &msg)
                .await?;
            return Ok(PassOutcome::Stopped(msg));
        };
        let msg = format!(
            "public main is {seen}, neither P {} nor R {} of attempt {}; nothing is pushed or forced",
            short(&a.base_release),
            a.release_commit.as_deref().map_or("-", short),
            a.id
        );
        self.alert_once(&format!("foreign-main:{seen}"), &msg)
            .await?;
        Ok(PassOutcome::Stopped(msg))
    }

    async fn check_candidate(
        &mut self,
        public_api: &dyn ReleasePublicPort,
        r: &str,
        builds: Verdict,
    ) -> Result<Option<PassOutcome>> {
        let runs = match public_api.runs_at(&self.repo, r).await {
            Ok(runs) => runs,
            Err(Error::Unsupported(msg)) => {
                let msg = format!("FORGE-9 checks: {msg}");
                self.alert_once("checks-unsupported", &msg).await?;
                return Ok(Some(PassOutcome::Stopped(msg)));
            }
            Err(e) => return Err(e),
        };
        self.judge_candidate(&runs, builds).await
    }

    async fn judge_candidate(
        &mut self,
        runs: &[checks::WorkflowRun],
        builds: Verdict,
    ) -> Result<Option<PassOutcome>> {
        let a = self.attempt();
        // Older attempts only recorded the first observation.
        let pushed = a
            .candidate_push_at
            .as_deref()
            .or(a.candidate_seen_at.as_deref())
            .ok_or_else(|| invalid("stored attempt has no candidate push time"))?;
        let r = a
            .release_commit
            .as_deref()
            .ok_or_else(|| invalid("stored attempt has no release commit"))?;
        // The jobs stored with the attempt decide, never the configuration of the moment.
        if a.checks.is_empty() {
            return Err(invalid(format!(
                "FORGE-9: attempt {} stores no required checks; refusing to judge its candidate",
                a.id
            )));
        }
        match checks::judge(
            &a.checks,
            runs,
            &checks::candidate_branch(&a.id),
            r,
            since(pushed, self.candidate_time()?)?,
        ) {
            CheckVerdict::Pending(left) => {
                return Ok(Some(PassOutcome::Waiting(clean(&format!(
                    "attempt {} candidate checks pending: {}",
                    a.id,
                    left.join(", ")
                )))));
            }
            CheckVerdict::Failed(why) => {
                self.fail(format!("candidate checks failed: {}", why.join(", ")))
                    .await?;
            }
            CheckVerdict::Passed => {
                if let Verdict::Pending(why) = builds {
                    return Ok(Some(PassOutcome::Waiting(why)));
                }
                // Step 6: `promoting` is stored before the update is sent.
                if a.state == AttemptState::Checking {
                    self.attempt_mut().state = AttemptState::Promoting;
                    self.save("storing promoting").await?;
                }
            }
        }
        Ok(None)
    }

    async fn confirm_promotion(&mut self, main: Option<&str>) -> Result<Option<PassOutcome>> {
        let a = self.attempt().clone();
        let r = a
            .release_commit
            .ok_or_else(|| invalid("stored attempt has no release commit"))?;
        if main != Some(r.as_str()) {
            return self.foreign_main(main).await.map(Some);
        }
        // Step 7: it arrived; store `confirmed` with M as the new M-prev.
        // Once P advances, no other conditional push from P can win.
        self.rec.failures.retain(|f| f.id != a.id);
        for failure in &mut self.rec.failures {
            failure.promotion = None;
        }
        let confirmed = ConfirmedRelease {
            release_commit: r.clone(),
            fork_commit: a.fork_commit.clone(),
            tree: a.tree.clone(),
            history: a.history,
            attempt_id: Some(a.id.clone()),
            tag: a.tag.clone(),
            manifest: a.manifest.clone(),
            confirmed_at: Some(self.now.to_rfc3339()),
        };
        self.rec.confirmed = Some(confirmed);
        if let Some(tag) = &a.tag
            && !self.rec.tag_handoffs.iter().any(|h| h.attempt == a.id)
        {
            self.rec.tag_handoffs.push(TagHandoff {
                tag: tag.clone(),
                attempt: a.id.clone(),
                fork_commit: a.fork_commit.clone(),
                release_commit: r.clone(),
            });
        }
        let am = self.attempt_mut();
        am.state = AttemptState::Confirmed;
        am.failure = None;
        am.owed = Some(OwedSteps::default());
        self.save("storing confirmed").await?;
        Ok(None)
    }

    /// Store the failure before cleanup. A prior push may still arrive, so keep
    /// Promoting recoverable until we reconcile main, including after a restart.
    async fn fail(&mut self, reason: String) -> Result<()> {
        let a = self.attempt_mut();
        if a.state != AttemptState::Promoting {
            a.state = AttemptState::Failed;
        }
        a.failure = Some(clean(&reason));
        self.save("storing a failed attempt").await
    }
}

/// Endpoints and the workspace a pass pushes from.
struct Remotes<'a> {
    fork: GitEndpoint,
    public: GitEndpoint,
    ws: Option<ReleaseWorkspace>,
    opts: &'a PassOpts<'a>,
}

enum ForkPublic {
    AtBase,
    AtRelease,
    Unexpected { seen: String, message: String },
}

impl Remotes<'_> {
    async fn ws(&mut self) -> Result<&ReleaseWorkspace> {
        if self.ws.is_none() {
            self.ws = Some(ReleaseWorkspace::new().await?);
        }
        Ok(self.ws.as_ref().expect("set above"))
    }

    /// Push `commit` to a fork ref together with the fork's release epoch (#857), so a
    /// displaced holder's push is refused atomically. `expected_old` empty means create-only.
    async fn push_fork_fenced(
        &mut self,
        lease: &ReleaseLease,
        commit: &str,
        target_ref: &str,
        expected_old: &str,
    ) -> Result<()> {
        let owner = lease.identity()?;
        // Installed on the fork when the lease was taken, before ownership took effect (#857).
        let epoch = lease.fork_epoch().ok_or_else(|| {
            Error::LeaseLost("release lease lacks a pre-installed fork release epoch".into())
        })?;
        let fork = self.fork.clone();
        let ws = self.ws().await?;
        let next = ws
            .push_ref_fenced(&fork, commit, target_ref, expected_old, &owner, &epoch)
            .await?;
        lease.set_fork_epoch(next);
        Ok(())
    }

    async fn fork_public(&mut self, p: &str, r: &str) -> Result<ForkPublic> {
        let fork = self.fork.clone();
        let current = self
            .ws()
            .await?
            .remote_ref(&fork, "refs/heads/public")
            .await?;
        Ok(match current.as_deref() {
            Some(c) if c == r => ForkPublic::AtRelease,
            Some(c) if c == p => ForkPublic::AtBase,
            other => {
                let seen = other.map_or("<absent>", short).to_string();
                let message = format!(
                    "fork public is {seen}, neither P {} nor R {}; not moved",
                    short(p),
                    short(r)
                );
                ForkPublic::Unexpected { seen, message }
            }
        })
    }

    /// Make sure the workspace holds `R`: fetch it from the fork's release ref, or rebuild it
    /// from the stored attempt and check it is the same commit.
    async fn ensure_release_commit(&mut self, a: &ReleaseAttempt) -> Result<String> {
        let r = a
            .release_commit
            .clone()
            .ok_or_else(|| invalid("attempt has no release commit"))?;
        let fork = self.fork.clone();
        let public = self.public.clone();
        let branch = self.opts.prepare.branch;
        let identity = self.opts.prepare.identity;
        let ws = self.ws().await?;
        if ws.commit_exists(&r).await? {
            return Ok(r);
        }
        if ws
            .fetch_ref_full(&fork, &fork_release_ref(&a.id), "refs/remotes/fork/release")
            .await?
            .as_deref()
            == Some(r.as_str())
        {
            return Ok(r);
        }
        ws.fetch_branch(&public, branch, "refs/remotes/public/main")
            .await?;
        ws.fetch_branch(&fork, branch, "refs/remotes/fork/main")
            .await?;
        let message = a
            .message
            .as_deref()
            .ok_or_else(|| invalid("attempt has no stored message for R"))?;
        let created = replies::parse_time(
            a.created_at
                .as_deref()
                .ok_or_else(|| invalid("attempt has no creation time"))?,
        )?;
        let parents: Vec<&str> = a.parents.iter().map(String::as_str).collect();
        let rebuilt = ws
            .commit_tree(&a.tree, &parents, message, identity, created)
            .await?;
        if rebuilt != r {
            return Err(invalid(format!(
                "rebuilt release commit {} differs from stored R {}",
                short(&rebuilt),
                short(&r)
            )));
        }
        Ok(r)
    }
}

/// Run one release pass for `opts.prepare.repo` (§12.6). Safe to run again at any point.
pub async fn release_pass(
    fork_port: &dyn ReleaseForgePort,
    public_port: &dyn ReleaseForgePort,
    public_api: &dyn ReleasePublicPort,
    store: &dyn ReleaseStore,
    alerts: &dyn ReleaseAlerts,
    opts: &PassOpts<'_>,
) -> Result<PassOutcome> {
    pass_with_tick(
        fork_port,
        public_port,
        public_api,
        store,
        alerts,
        opts,
        None,
    )
    .await
}

pub(super) async fn pass_with_tick(
    fork_port: &dyn ReleaseForgePort,
    public_port: &dyn ReleaseForgePort,
    public_api: &dyn ReleasePublicPort,
    store: &dyn ReleaseStore,
    alerts: &dyn ReleaseAlerts,
    opts: &PassOpts<'_>,
    tick: Option<ScheduledTick<'_>>,
) -> Result<PassOutcome> {
    crate::bump::check_repo(opts.prepare.repo)?;
    let repo = repo_key(opts.prepare.repo);
    // Taking the lease fences the hub record and the fork before ownership takes effect (#857).
    let fork_ep = fork_port.git_endpoint(&repo)?;
    if let Some(bump) = store.load_bump(&repo).await? {
        bump.check_git(&fork_ep, &public_port.git_endpoint(&repo)?)?;
    }
    let lease =
        acquire_release_lease_waiting(store, &repo, opts.holder, Some(&fork_ep), LEASE_WAIT)
            .await?;
    let out = pass_held(
        &lease,
        fork_port,
        public_port,
        public_api,
        store,
        alerts,
        opts,
        &repo,
        tick,
    )
    .await;
    let _ = lease.release().await;
    out
}

#[allow(clippy::too_many_arguments)]
async fn pass_held(
    lease: &ReleaseLease,
    fork_port: &dyn ReleaseForgePort,
    public_port: &dyn ReleaseForgePort,
    public_api: &dyn ReleasePublicPort,
    store: &dyn ReleaseStore,
    alerts: &dyn ReleaseAlerts,
    opts: &PassOpts<'_>,
    repo: &str,
    tick: Option<ScheduledTick<'_>>,
) -> Result<PassOutcome> {
    if tick.as_ref().is_some_and(ScheduledTick::expired) {
        return Ok(PassOutcome::Nothing("release-back tick expired".into()));
    }
    let now = opts.prepare.now;
    let (rec, rev) = store.load_record(repo).await?.unwrap_or_default();
    if let Some((m, tag)) = opts.expected {
        let bump = store.load_bump(repo).await?;
        if !bump.is_some_and(|b| {
            !b.done && !b.superseded && b.landed.as_deref() == Some(m) && b.tag == tag
        }) {
            return Err(invalid("the recorded bump changed before release-back"));
        }
        if let Some(handoff) = rec
            .tag_handoffs
            .iter()
            .find(|h| h.fork_commit == m && h.tag == tag)
        {
            return Ok(PassOutcome::Released {
                attempt: handoff.attempt.clone(),
                release_commit: handoff.release_commit.clone(),
            });
        }
        if rec
            .attempt
            .as_ref()
            .is_some_and(|a| a.fork_commit != m || a.tag.as_deref() != Some(tag))
        {
            return Err(invalid(
                "active release attempt belongs to a different bump",
            ));
        }
    }
    let handled = tick.is_some_and(|tick| {
        rec.scheduled_pass
            .as_ref()
            .is_some_and(|pass| pass.handled(tick, rec.attempt.as_ref().map(|a| a.id.as_str())))
    });
    let mut pass = Pass {
        lease,
        store,
        alerts,
        repo: repo.to_string(),
        rec,
        rev,
        now,
        clock: opts.clock,
        // An older delivery can reconcile a late push but must not replace a newer marker.
        tick: tick.filter(|_| !handled),
    };
    let mut remotes = Remotes {
        fork: fork_port.git_endpoint(repo)?,
        public: public_port.git_endpoint(repo)?,
        ws: None,
        opts,
    };
    let recovered = recover_closed_promotion(&mut pass, &mut remotes).await?;
    if handled && recovered.is_none() {
        return Ok(PassOutcome::Nothing(
            "release-back tick already handled".into(),
        ));
    }
    pass.flush_owed_alerts().await?;

    let mut outcome = if let Some(outcome) = recovered {
        outcome
    } else if let Some(attempt) = &pass.rec.attempt {
        if pass.tick.is_some() {
            pass.remember_tick(Some(attempt.id.clone()));
            pass.save("recording the scheduled pass on the active attempt")
                .await?;
        }
        drive(&mut pass, &mut remotes, fork_port, public_api, now).await?
    } else {
        match start_attempt(&mut pass, &mut remotes, fork_port, public_port, opts).await? {
            Some(stop) => stop,
            None => drive(&mut pass, &mut remotes, fork_port, public_api, now).await?,
        }
    };
    if !matches!(outcome, PassOutcome::Stopped(_))
        && let Some(stop) = sweep_candidates(&mut pass, &mut remotes).await?
    {
        outcome = stop;
    }

    // Replies are reconciled on every pass. Trouble with them never hides what happened to
    // the attempt; the next pass reconciles again.
    let replies = settle_replies(&mut pass, public_api, opts.reply_author, now).await;
    let outcome = match (outcome, replies) {
        (o @ (PassOutcome::Nothing(_) | PassOutcome::Waiting(_)), Err(e)) => {
            drop(o);
            Err(e)
        }
        (PassOutcome::Nothing(_), Ok(Some(wait))) => Ok(PassOutcome::Waiting(wait)),
        (o, _) => Ok(o),
    }?;
    if pass.tick.is_some() {
        pass.remember_tick(None);
        pass.save("completing the scheduled release-back pass")
            .await?;
    }
    Ok(outcome)
}

/// Steps 1 to 4 for a new attempt. Returns an outcome when the pass stops before one exists.
async fn start_attempt(
    pass: &mut Pass<'_>,
    remotes: &mut Remotes<'_>,
    fork_port: &dyn ReleaseForgePort,
    public_port: &dyn ReleaseForgePort,
    opts: &PassOpts<'_>,
) -> Result<Option<PassOutcome>> {
    let now = opts.prepare.now;
    // FORGE-9: after three failed attempts in a day, releases hold for the controller.
    let recent = |f: &FailedAttempt| since(&f.at, now).is_ok_and(|d| d < DAY);
    let failures: Vec<_> = pass.rec.failures.iter().filter(|f| recent(f)).collect();
    if failures.len() >= MAX_FAILURES_PER_DAY {
        let first = &failures[0];
        let msg = format!(
            "{} failed attempts within a day (first {}); releases hold for the controller",
            failures.len(),
            first.id
        );
        pass.alert_record_once(&format!("hold:{}", first.id), &msg)
            .await?;
        return Ok(Some(PassOutcome::Held(msg)));
    }
    if opts.checks.is_empty() {
        return Err(invalid(format!(
            "FORGE-9: configure [release.repos.{}] checks before releasing back",
            pass.repo
        )));
    }
    let live: Vec<String> = failures.iter().map(|f| format!("hold:{}", f.id)).collect();

    // Step 1: make sure of the baseline under the lease already held.
    ensure_baseline_held(
        pass.lease,
        fork_port,
        public_port,
        pass.store,
        &pass.repo,
        opts.prepare.branch,
        opts.prepare.legacy_archive,
    )
    .await?;
    let (rec, rev) = pass
        .store
        .load_record(&pass.repo)
        .await?
        .unwrap_or_default();
    pass.rec = rec;
    pass.rev = rev;
    // The hold expires independently of an in-flight promotion from the same P.
    pass.rec
        .failures
        .retain(|f| f.promotion.is_some() || recent(f));
    pass.rec
        .alerted
        .retain(|k| !k.starts_with("hold:") || live.contains(k));

    // Steps 1 and 2: P, M-prev, M, FORGE-8 and the manifest; step 4's R is built in memory.
    let prepared = match prepare_release_for_pass(
        fork_port,
        public_port,
        pass.store,
        &opts.prepare,
        pass.tick.is_some(),
    )
    .await?
    {
        Preparation::Ready(prepared) => *prepared,
        Preparation::Unchanged(reason) => return Ok(Some(PassOutcome::Nothing(reason))),
        Preparation::RepairRequired(reason) => return Ok(Some(PassOutcome::Stopped(reason))),
    };
    let plan = &prepared.plan;
    if let Some((m, tag)) = opts.expected
        && (plan.fork_commit != m || plan.version.as_ref().map(|v| v.tag.as_str()) != Some(tag))
    {
        return Err(invalid("prepared release differs from the requested bump"));
    }
    if !plan.manifest.fixes_public_issues.is_empty() && opts.reply_author.is_none() {
        return Err(invalid(
            "FORGE-11: configure [release] reply_author before a release that closes public issues",
        ));
    }
    // Steps 3 and 4: the attempt with R, stored before anything is pushed.
    pass.rec.attempt = Some(ReleaseAttempt {
        id: plan.attempt_id.clone(),
        base_release: plan.base_release.clone(),
        base_fork_commit: plan.base_fork_commit.clone(),
        fork_commit: plan.fork_commit.clone(),
        tree: plan.tree.clone(),
        history: plan.history,
        tag: plan.version.as_ref().map(|v| v.tag.clone()),
        release_commit: Some(plan.release_commit.clone()),
        manifest: plan.manifest.clone(),
        state: AttemptState::Prepared,
        created_at: Some(now.to_rfc3339()),
        parents: plan.parents.clone(),
        message: Some(plan.message.clone()),
        candidate_push_at: None,
        candidate_seen_at: None,
        failure: None,
        alerted: Vec::new(),
        owed: None,
        checks: opts.checks.to_vec(),
        builds: None,
    });
    pass.remember_tick(Some(plan.attempt_id.clone()));
    pass.save("storing the release attempt").await?;
    remotes.ws = Some(prepared.workspace);
    Ok(None)
}

/// Drive the stored attempt through the recovery table until it waits, stops or is done.
async fn drive(
    pass: &mut Pass<'_>,
    remotes: &mut Remotes<'_>,
    fork_port: &dyn ReleaseForgePort,
    public_api: &dyn ReleasePublicPort,
    now: DateTime<Utc>,
) -> Result<PassOutcome> {
    let recovering_promotion = pass.attempt().state == AttemptState::Promoting;
    loop {
        let a = pass.attempt().clone();
        let p = a.base_release.clone();
        let r = a
            .release_commit
            .clone()
            .ok_or_else(|| invalid("stored attempt has no release commit"))?;
        match a.state {
            AttemptState::Prepared => {
                let main = remotes.public_main().await?;
                if main.as_deref() != Some(p.as_str()) {
                    return pass.foreign_main(main.as_deref()).await;
                }
                let fork = remotes.fork.clone();
                let fork_ref = fork_release_ref(&a.id);
                let current = remotes.ws().await?.remote_ref(&fork, &fork_ref).await?;
                match current.as_deref() {
                    Some(c) if c == r => {}
                    None => {
                        remotes.ensure_release_commit(&a).await?;
                        pass.lease.confirm("keeping R on the fork").await?;
                        remotes
                            .push_fork_fenced(pass.lease, &r, &fork_ref, "")
                            .await?;
                    }
                    Some(other) => {
                        pass.fail(format!(
                            "fork {fork_ref} names {}, not R {}",
                            short(other),
                            short(&r)
                        ))
                        .await?;
                        continue;
                    }
                }
                let builds = remotes.opts.builds.plan(&pass.repo, &r).await?;
                pass.attempt_mut().builds = Some(builds);
                pass.attempt_mut().state = AttemptState::Checking;
                pass.save("storing checking").await?;
            }
            AttemptState::Checking => {
                let main = remotes.public_main().await?;
                if main.as_deref() != Some(p.as_str()) {
                    return pass.foreign_main(main.as_deref()).await;
                }
                // Start both jobs before the candidate push. Hosted checks
                // can run while the builders are working.
                let builds = pass.builds(remotes.opts.builds, &r).await?;
                if let Verdict::Failed(reason) = builds {
                    pass.fail(reason).await?;
                    continue;
                }
                let branch = checks::candidate_branch(&a.id);
                let full = format!("refs/heads/{branch}");
                let public = remotes.public.clone();
                let current = remotes.ws().await?.remote_ref(&public, &full).await?;
                match current.as_deref() {
                    Some(c) if c == r => {}
                    None if a.candidate_seen_at.is_some() => {
                        pass.fail(format!(
                            "candidate {branch} was deleted before its checks ended"
                        ))
                        .await?;
                        continue;
                    }
                    None => {
                        remotes.ensure_release_commit(&a).await?;
                        // A stop before sending leaves the ref absent. Only a new
                        // create can replace that intent. Rediscovering R above
                        // keeps the original time even if the response was lost.
                        pass.attempt_mut().candidate_push_at =
                            Some(pass.candidate_time()?.to_rfc3339());
                        pass.save("storing the candidate push intent").await?;
                        pass.lease.confirm("pushing the release candidate").await?;
                        remotes
                            .ws()
                            .await?
                            .push_ref(&public, &r, &full, Some(""))
                            .await?;
                    }
                    Some(other) => {
                        pass.fail(format!(
                            "candidate {branch} names {}, not R {}",
                            short(other),
                            short(&r)
                        ))
                        .await?;
                        continue;
                    }
                }
                if a.candidate_seen_at.is_none() {
                    if pass.attempt().candidate_push_at.is_none() {
                        pass.fail(format!("candidate {branch} at R has no recorded push time"))
                            .await?;
                        continue;
                    }
                    pass.attempt_mut().candidate_seen_at =
                        Some(pass.candidate_time()?.to_rfc3339());
                    pass.save("recording the candidate at R").await?;
                }
                if let Some(stop) = pass.check_candidate(public_api, &r, builds).await? {
                    return Ok(stop);
                }
            }
            AttemptState::Promoting => {
                let mut main = remotes.public_main().await?;
                if main.as_deref() == Some(p.as_str()) {
                    if a.failure.is_some() {
                        return close_failed(pass, remotes, &a, &r, now).await;
                    }
                    // The update did not arrive: send the same conditional update again.
                    remotes.ensure_release_commit(&a).await?;
                    if a.tag.is_some() {
                        fork_port.check_version_blockers(&pass.repo).await?;
                    }
                    let builds = pass.builds(remotes.opts.builds, &r).await?;
                    if let Verdict::Failed(why) = builds {
                        pass.fail(why).await?;
                        continue;
                    }
                    // A restart skipped Checking. A newer hosted run can supersede its green result.
                    if recovering_promotion {
                        if let Some(stop) = pass.check_candidate(public_api, &r, builds).await? {
                            return Ok(stop);
                        }
                        if pass.attempt().failure.is_some() {
                            // Reconcile a push that arrived during the hosted read or failure write.
                            continue;
                        }
                    } else if let Verdict::Pending(why) = builds {
                        return Ok(PassOutcome::Waiting(why));
                    }
                    pass.lease.confirm("updating the public main").await?;
                    let public = remotes.public.clone();
                    let target = format!("refs/heads/{}", remotes.opts.prepare.branch);
                    let sent = remotes
                        .ws()
                        .await?
                        .push_ref(&public, &r, &target, Some(&p))
                        .await;
                    main = remotes.public_main().await?;
                    if main.as_deref() == Some(p.as_str()) {
                        sent?;
                        return Err(invalid(format!(
                            "public main stayed at P {} after the update to R {}; the attempt stays promoting",
                            short(&p),
                            short(&r)
                        )));
                    }
                }
                if recovering_promotion
                    && main.as_deref() == Some(&r)
                    && let Some(stop) = check_recovery_public(pass, remotes, &a, &r).await?
                {
                    return Ok(stop);
                }
                if let Some(stop) = pass.confirm_promotion(main.as_deref()).await? {
                    return Ok(stop);
                }
            }
            AttemptState::Confirmed => {
                return finish_owed(pass, remotes, &a, &p, &r).await;
            }
            AttemptState::Failed => {
                let main = remotes.public_main().await?;
                if main.as_deref() != Some(p.as_str()) {
                    return pass.foreign_main(main.as_deref()).await;
                }
                return close_failed(pass, remotes, &a, &r, now).await;
            }
        }
    }
}

/// The public `main` values the recovery table accepts for what is stored now.
fn accepted_mains(rec: &ReleaseBackRecord) -> Vec<String> {
    match &rec.attempt {
        Some(a) => {
            let r = a.release_commit.clone();
            match a.state {
                AttemptState::Prepared | AttemptState::Checking | AttemptState::Failed => {
                    vec![a.base_release.clone()]
                }
                AttemptState::Promoting => {
                    std::iter::once(a.base_release.clone()).chain(r).collect()
                }
                AttemptState::Confirmed => r.into_iter().collect(),
            }
        }
        None => rec
            .confirmed
            .as_ref()
            .map(|c| c.release_commit.clone())
            .or_else(|| rec.initial_public.clone())
            .into_iter()
            .collect(),
    }
}

/// The sweep needs independent evidence for the attempt's R and a fresh main
/// before each conditional delete.
trait CandidateRefs {
    async fn candidates(&mut self) -> Result<Vec<(String, String)>>;
    async fn archived(&mut self, id: &str) -> Result<Option<String>>;
    async fn public_main(&mut self) -> Result<Option<String>>;
    async fn delete(&mut self, name: &str, expected: &str) -> Result<()>;
}

impl CandidateRefs for Remotes<'_> {
    async fn candidates(&mut self) -> Result<Vec<(String, String)>> {
        let public = self.public.clone();
        self.ws()
            .await?
            .remote_refs(&public, "refs/heads/release/candidate-*")
            .await
    }

    async fn archived(&mut self, id: &str) -> Result<Option<String>> {
        let fork = self.fork.clone();
        self.ws()
            .await?
            .remote_ref(&fork, &fork_release_ref(id))
            .await
    }

    async fn public_main(&mut self) -> Result<Option<String>> {
        let ep = self.public.clone();
        let branch = format!("refs/heads/{}", self.opts.prepare.branch);
        self.ws().await?.remote_ref(&ep, &branch).await
    }

    async fn delete(&mut self, name: &str, expected: &str) -> Result<()> {
        let public = self.public.clone();
        self.ws().await?.delete_ref(&public, name, expected).await
    }
}

async fn delete_at_accepted_main(
    pass: &mut Pass<'_>,
    refs: &mut impl CandidateRefs,
    name: &str,
    r: &str,
) -> Result<Option<PassOutcome>> {
    let main = refs.public_main().await?;
    if !main
        .as_ref()
        .is_some_and(|m| accepted_mains(&pass.rec).contains(m))
    {
        return pass.foreign_main(main.as_deref()).await.map(Some);
    }
    pass.lease.confirm("deleting the release candidate").await?;
    refs.delete(name, r).await?;
    Ok(None)
}

/// Step 4's create-only fork archive outlives the daily failure list. A delayed
/// create can be cleaned up indefinitely, but a branch moved away from R stays.
async fn sweep_candidates(
    pass: &mut Pass<'_>,
    refs: &mut impl CandidateRefs,
) -> Result<Option<PassOutcome>> {
    for (name, sha) in refs.candidates().await? {
        let Some(id) = name.strip_prefix("refs/heads/release/candidate-") else {
            continue;
        };
        // The wildcard also matches nested names. Fork recovery markers and
        // the lease epoch are not attempt archives (§12.6).
        if check_attempt_id(id).is_err()
            || matches!(id, "epoch" | "closing" | "closed")
            || pass.rec.attempt.as_ref().is_some_and(|a| a.id == id)
            || refs.archived(id).await?.as_deref() != Some(&sha)
        {
            continue;
        }
        if let Some(stop) = delete_at_accepted_main(pass, refs, &name, &sha).await? {
            return Ok(Some(stop));
        }
    }
    Ok(None)
}

/// Step 7's owed steps, each done once and stored.
async fn finish_owed(
    pass: &mut Pass<'_>,
    remotes: &mut Remotes<'_>,
    a: &ReleaseAttempt,
    p: &str,
    r: &str,
) -> Result<PassOutcome> {
    let owed = a.owed.clone().unwrap_or_default();
    // The table's row for `confirmed` is main at R exactly; anything else stops before each
    // owed step, so `public` never names a commit the public `main` lacks.
    let main = remotes.public_main().await?;
    if main.as_deref() != Some(r) {
        return pass.foreign_main(main.as_deref()).await;
    }
    if !owed.public_moved {
        match remotes.fork_public(p, r).await? {
            ForkPublic::AtRelease => {}
            ForkPublic::AtBase => {
                remotes.ensure_release_commit(a).await?;
                pass.lease.confirm("moving the fork's public").await?;
                remotes
                    .push_fork_fenced(pass.lease, r, "refs/heads/public", p)
                    .await?;
            }
            ForkPublic::Unexpected { seen, message } => {
                pass.alert_once(&format!("fork-public:{seen}"), &message)
                    .await?;
                return Ok(PassOutcome::Stopped(message));
            }
        }
        pass.attempt_mut().owed.get_or_insert_default().public_moved = true;
        pass.save("storing the moved public").await?;
    }
    if !owed.candidate_deleted {
        if let Some(stop) = delete_candidate(pass, remotes, a, r).await? {
            return Ok(stop);
        }
        pass.attempt_mut()
            .owed
            .get_or_insert_default()
            .candidate_deleted = true;
        pass.save("storing the deleted candidate").await?;
    }
    if !owed.replies_queued {
        let repo = pass.repo.clone();
        let body_for = |n: u64| {
            format!(
                "Released in {r} ({repo} release attempt {}).\n\n{}",
                a.id,
                replies::marker(&repo, n, "released")
            )
        };
        let mut queued = Vec::new();
        for &n in &a.manifest.fixes_public_issues {
            if pass
                .rec
                .replies
                .iter()
                .any(|x| x.number == n && x.kind == "released")
            {
                continue;
            }
            queued.push(ReplyRecord {
                number: n,
                kind: "released".into(),
                attempt: a.id.clone(),
                body: body_for(n),
                requests: Vec::new(),
                kept: None,
                settled: false,
                closed_at: None,
            });
        }
        pass.rec.replies.extend(queued);
        pass.attempt_mut()
            .owed
            .get_or_insert_default()
            .replies_queued = true;
        pass.save("queueing release replies").await?;
    }
    pass.rec.attempt = None;
    pass.save("closing the confirmed attempt").await?;
    Ok(PassOutcome::Released {
        attempt: a.id.clone(),
        release_commit: r.to_string(),
    })
}

/// Delete the attempt's candidate branch, only while it still names R.
async fn delete_candidate(
    pass: &mut Pass<'_>,
    remotes: &mut Remotes<'_>,
    a: &ReleaseAttempt,
    r: &str,
) -> Result<Option<PassOutcome>> {
    let full = format!("refs/heads/{}", checks::candidate_branch(&a.id));
    let public = remotes.public.clone();
    let current = remotes.ws().await?.remote_ref(&public, &full).await?;
    match current.as_deref() {
        None => Ok(None),
        Some(c) if c == r => delete_at_accepted_main(pass, remotes, &full, r).await,
        Some(other) => {
            let msg = format!(
                "candidate {full} names {}, not R {}; left in place",
                short(other),
                short(r)
            );
            pass.alert_once("candidate-moved", &msg).await?;
            Ok(None)
        }
    }
}

/// Check the fork before confirmation (§12.6). A record-level alert leaves any
/// active successor intact, including on a crash during delivery.
async fn check_recovery_public(
    pass: &mut Pass<'_>,
    remotes: &mut Remotes<'_>,
    a: &ReleaseAttempt,
    r: &str,
) -> Result<Option<PassOutcome>> {
    if let ForkPublic::Unexpected { seen, message } =
        remotes.fork_public(&a.base_release, r).await?
    {
        pass.alert_record_once(&format!("fork-public:{}:{seen}", a.id), &message)
            .await?;
        return Ok(Some(PassOutcome::Stopped(message)));
    }
    Ok(None)
}

/// A push can arrive during failure cleanup or after its last write. Only the exact
/// R of a promotion from the still-current P can supersede a later attempt on P.
async fn recover_closed_promotion(
    pass: &mut Pass<'_>,
    remotes: &mut Remotes<'_>,
) -> Result<Option<PassOutcome>> {
    let rec = &pass.rec;
    if rec.closed_at.is_some()
        || rec.pending_public_move.is_some()
        || !rec.failures.iter().any(|f| f.promotion.is_some())
    {
        return Ok(None);
    }
    let Some(base) = rec
        .confirmed
        .as_ref()
        .map(|c| c.release_commit.as_str())
        .or(rec.baseline.as_deref())
        .or(rec.initial_public.as_deref())
    else {
        return Ok(None);
    };
    let Some(main) = remotes.public_main().await? else {
        return Ok(None);
    };
    if main == base {
        return Ok(None);
    }
    let Some(a) = rec.failures.iter().find_map(|f| {
        f.promotion.as_deref().filter(|a| {
            a.id == f.id
                && a.state == AttemptState::Promoting
                && a.base_release == base
                && a.release_commit.as_deref() == Some(&main)
        })
    }) else {
        if rec.attempt.is_some() {
            return Ok(None); // The active attempt judges its own P and R.
        }
        let msg = format!(
            "public main {} is neither P {} nor a stored promotion",
            short(&main),
            short(base)
        );
        pass.alert_record_once(&format!("foreign-main:{main}"), &msg)
            .await?;
        return Ok(Some(PassOutcome::Stopped(msg)));
    };
    a.validate()?;
    if let Some((m, tag)) = remotes.opts.expected
        && (a.fork_commit != m || a.tag.as_deref() != Some(tag))
    {
        return Err(invalid("late promotion belongs to a different bump"));
    }
    let recovered = a.clone();
    if let Some(stop) = check_recovery_public(pass, remotes, &recovered, &main).await? {
        return Ok(Some(stop));
    }
    // The confirmation write must bind this tick even if we crash just after closing R.
    pass.remember_tick(Some(recovered.id.clone()));
    pass.rec.attempt = Some(recovered);
    if let Some(stop) = pass.confirm_promotion(Some(&main)).await? {
        return Ok(Some(stop));
    }
    let confirmed = pass.attempt().clone();
    finish_owed(pass, remotes, &confirmed, &confirmed.base_release, &main)
        .await
        .map(Some)
}

/// With main verified at P, alert once, delete the candidate, record the failure and close it.
async fn close_failed(
    pass: &mut Pass<'_>,
    remotes: &mut Remotes<'_>,
    a: &ReleaseAttempt,
    r: &str,
    now: DateTime<Utc>,
) -> Result<PassOutcome> {
    let reason = a.failure.clone().unwrap_or_else(|| "failed".into());
    pass.alert_once(
        "failed",
        &format!(
            "attempt {} failed with public main last seen at {}: {reason}. The fix lands on the fork.",
            a.id,
            short(&a.base_release)
        ),
    )
    .await?;
    if let Some(stop) = delete_candidate(pass, remotes, a, r).await? {
        return Ok(stop);
    }
    let closed = pass.rec.attempt.take().expect("closing a stored attempt");
    pass.rec.failures.push(FailedAttempt {
        id: a.id.clone(),
        at: now.to_rfc3339(),
        reason: reason.clone(),
        promotion: (closed.state == AttemptState::Promoting).then(|| Box::new(closed)),
    });
    pass.save("closing the failed attempt").await?;
    if let Some(outcome) = recover_closed_promotion(pass, remotes).await? {
        return Ok(outcome);
    }
    Ok(PassOutcome::Failed {
        attempt: a.id.clone(),
        reason,
    })
}

/// Reconcile every stored reply (FORGE-11). Returns a wait reason while any reply is unsettled.
async fn settle_replies(
    pass: &mut Pass<'_>,
    public_api: &dyn ReleasePublicPort,
    author: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<String>> {
    if pass.rec.replies.is_empty() {
        return Ok(None);
    }
    let author = author.ok_or_else(|| {
        invalid("FORGE-11: configure [release] reply_author to reconcile release replies")
    })?;
    let mut i = 0;
    while i < pass.rec.replies.len() {
        let mut reply = pass.rec.replies[i].clone();
        let repo = pass.repo.clone();
        let next =
            replies::reconcile(public_api, pass.lease, &repo, author, &mut reply, now).await?;
        match next {
            ReplyNext::Done => {
                pass.rec.replies.remove(i);
                pass.save("ending a settled reply").await?;
                continue;
            }
            ReplyNext::Wait => {
                if reply != pass.rec.replies[i] {
                    pass.rec.replies[i] = reply;
                    pass.save("recording a reply scan").await?;
                }
            }
            ReplyNext::Send => {
                // The send is stored, with its time, before the request.
                reply.requests.push(now.to_rfc3339());
                pass.rec.replies[i] = reply.clone();
                pass.save("storing a reply request").await?;
                // A lost or failed request is covered by the stored time: the next pass waits
                // out the limit, scans, and sends again only if no reply is visible.
                let _ = public_api
                    .post_comment(&repo, reply.number, &reply.body)
                    .await;
            }
        }
        i += 1;
    }
    let open = pass.rec.replies.iter().filter(|r| !r.settled).count();
    Ok((open > 0).then(|| format!("{open} release replies not yet settled")))
}

#[cfg(test)]
mod scripted {
    use super::*;
    use crate::release_back::store::MemoryReleaseStore;
    use std::sync::Mutex;
    #[derive(Default)]
    struct Notices(Mutex<Vec<String>>);
    impl ReleaseAlerts for Notices {
        fn alert<'a>(&'a self, _: &'a str, id: &'a str, _: &'a str) -> BoxFuture<'a, Result<()>> {
            self.0.lock().unwrap().push(id.to_string());
            Box::pin(async { Ok(()) })
        }
        fn evidence_window(&self) -> Duration {
            Duration::from_secs(3600)
        }
    }

    fn checking(p: &str, r: &str) -> ReleaseBackRecord {
        let mut rec = ReleaseBackRecord::from_baseline(p);
        rec.attempt = Some(
            serde_json::from_value(serde_json::json!({
                "id":"one","base_release":p,"base_fork_commit":p,"fork_commit":"c".repeat(40),
                "tree":"d".repeat(40),"history":"full","release_commit":r,"tag":"v1",
                "manifest":{"from_fork_commit":p,"to_fork_commit":"c".repeat(40),"entries":[]},
                "state":"checking","checks":[{"workflow":"ci.yml","job":"test"}]
            }))
            .unwrap(),
        );
        rec
    }

    #[tokio::test]
    async fn sweep_checks_main_between_deletes_and_keeps_the_active_candidate() {
        struct Refs {
            main: String,
            after_delete: Option<String>,
            branches: Vec<(String, String)>,
        }
        impl CandidateRefs for Refs {
            async fn candidates(&mut self) -> Result<Vec<(String, String)>> {
                Ok(self.branches.clone())
            }
            async fn archived(&mut self, id: &str) -> Result<Option<String>> {
                Ok(match id {
                    "first" => Some("c".repeat(40)),
                    "second" => Some("d".repeat(40)),
                    "unrelated" => None,
                    _ => panic!("unexpected archive read: {id}"),
                })
            }
            async fn public_main(&mut self) -> Result<Option<String>> {
                Ok(Some(self.main.clone()))
            }
            async fn delete(&mut self, name: &str, expected: &str) -> Result<()> {
                let index = self.branches.iter().position(|(n, _)| n == name).unwrap();
                assert_eq!(self.branches.remove(index).1, expected);
                if let Some(x) = self.after_delete.take() {
                    self.main = x;
                }
                Ok(())
            }
        }
        let p = "a".repeat(40);
        let r = "b".repeat(40);
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let clock = hgl_ai_bus::ScriptedClock::new(now.timestamp());
        let branch = |id, sha| (format!("refs/heads/{}", checks::candidate_branch(id)), sha);
        let active = branch("one", r.clone());
        let unrelated = branch("unrelated", p.clone());
        let second = branch("second", "d".repeat(40));
        for foreign in [true, false] {
            let store = MemoryReleaseStore::new();
            let lease = store
                .acquire_release_lease("demo", "test", None)
                .await
                .unwrap();
            let alerts = Notices::default();
            let mut pass = Pass {
                lease: &lease,
                store: &store,
                alerts: &alerts,
                repo: "demo".into(),
                rec: checking(&p, &r),
                rev: 0,
                now,
                clock: &clock,
                tick: None,
            };
            let mut refs = Refs {
                main: p.clone(),
                after_delete: foreign.then(|| "e".repeat(40)),
                branches: vec![
                    active.clone(),
                    unrelated.clone(),
                    branch("first", "c".repeat(40)),
                    second.clone(),
                ],
            };
            let stop = sweep_candidates(&mut pass, &mut refs).await.unwrap();
            if foreign {
                assert!(matches!(stop, Some(PassOutcome::Stopped(_))));
                (pass.rec, pass.rev) = store.load_record("demo").await.unwrap().unwrap();
                assert!(matches!(
                    sweep_candidates(&mut pass, &mut refs).await.unwrap(),
                    Some(PassOutcome::Stopped(_))
                ));
                assert_eq!(
                    refs.branches,
                    [active.clone(), unrelated.clone(), second.clone()]
                );
                assert_eq!(alerts.0.lock().unwrap().len(), 1);
            } else {
                assert_eq!(stop, None);
                assert_eq!(refs.branches, [active.clone(), unrelated.clone()]);
                assert!(alerts.0.lock().unwrap().is_empty());
            }
            lease.release().await.unwrap();
        }
    }

    #[tokio::test]
    async fn candidate_results_survive_a_restart_and_foreign_main_alerts_once() {
        let p = "a".repeat(40);
        let r = "b".repeat(40);
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let clock = hgl_ai_bus::ScriptedClock::new(now.timestamp());
        for conclusion in ["failure", "success"] {
            let store = MemoryReleaseStore::new();
            let lease = store
                .acquire_release_lease("demo", "test", None)
                .await
                .unwrap();
            let alerts = Notices::default();
            let rec = checking(&p, &r);
            let resume = |rec, rev| Pass {
                lease: &lease,
                store: &store,
                alerts: &alerts,
                repo: "demo".into(),
                rec,
                rev,
                now,
                clock: &clock,
                tick: None,
            };
            let mut pass = resume(rec, 0);
            pass.attempt_mut().candidate_seen_at = Some(now.to_rfc3339());
            assert!(matches!(
                pass.judge_candidate(&[], Verdict::Passed).await.unwrap(),
                Some(PassOutcome::Waiting(_))
            ));
            let run = checks::WorkflowRun {
                id: 1,
                workflow_path: "ci.yml".into(),
                event: "push".into(),
                head_branch: checks::candidate_branch("one"),
                head_sha: r.clone(),
                jobs: vec![checks::JobResult {
                    name: "test".into(),
                    status: "completed".into(),
                    conclusion: Some(conclusion.into()),
                }],
            };
            assert!(
                pass.judge_candidate(&[run], Verdict::Passed)
                    .await
                    .unwrap()
                    .is_none()
            );
            let (rec, rev) = store.load_record("demo").await.unwrap().unwrap();
            let mut restarted = resume(rec, rev);
            if conclusion == "failure" {
                assert_eq!(restarted.attempt().state, AttemptState::Failed);
                assert_eq!(accepted_mains(&restarted.rec), std::slice::from_ref(&p));
            } else {
                assert_eq!(restarted.attempt().state, AttemptState::Promoting);
                assert_eq!(accepted_mains(&restarted.rec), [p.clone(), r.clone()]);
                for _ in 0..2 {
                    assert!(matches!(
                        restarted.confirm_promotion(Some("other")).await.unwrap(),
                        Some(PassOutcome::Stopped(_))
                    ));
                    let (rec, rev) = store.load_record("demo").await.unwrap().unwrap();
                    restarted = resume(rec, rev);
                }
                assert_eq!(alerts.0.lock().unwrap().len(), 1);
                assert!(
                    restarted
                        .confirm_promotion(Some(&r))
                        .await
                        .unwrap()
                        .is_none()
                );
                let (rec, _) = store.load_record("demo").await.unwrap().unwrap();
                assert_eq!(rec.tag_handoffs.len(), 1);
                assert_eq!(accepted_mains(&rec), std::slice::from_ref(&r));
                assert_eq!(rec.attempt.unwrap().owed, Some(OwedSteps::default()));
            }
            lease.release().await.unwrap();
        }
    }
}
