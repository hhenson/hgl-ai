//! FORGE-17 and FORGE-12 on the hub: a version release bound to its commit and published
//! from the release commit R (#837).
//!
//! The version change lands on the fork as M (`HGL_BUILD/bump.<repo>`, `landed`). A release
//! back bound to M (slice 4a's binding) confirms R and hands the tag over (`tag_handoffs`).
//! One publication pass then goes as far as it can, storing each step before it acts:
//!
//! - M's tree, then R once its tree is checked equal to M's and its trailer names M;
//! - the publication intent (tag, R, an id) before the tag push (FORGE-12);
//! - the owner's create-only tag push at R, then a check that the tag names R;
//! - the release workflow's runs on the tag's ref at R: a run found by push or by hand is
//!   adopted; with none for [`RUN_WAIT`] a dispatch is stored, then the workflow is started on
//!   the tag's ref with the intent's id and R;
//! - the assets and the tap pull request verified at R, recorded after rechecking the tag.
//!
//! The owner alone supersedes a version that cannot pass ([`supersede`]): it is recorded as
//! never published, nothing is tagged for it, and the bar on M is lifted.

use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_proto::repo_key;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::git::ReleaseWorkspace;
use super::port::{BoxFuture, ReleaseForgePort};
use super::promote::{OwedAlert, ReleaseAlerts, TagHandoff};
use super::store::{ReleaseStore, acquire_release_lease_waiting};
use crate::{Error, Result, invalid, short};

/// FORGE-12: how long the runs on the tag's ref at R are listed before a dispatch.
pub const RUN_WAIT: Duration = Duration::from_secs(10 * 60);
/// Dispatches per workflow before the pass stops and alerts.
pub const MAX_DISPATCHES: usize = 3;
const LEASE_WAIT: Duration = Duration::from_secs(5);
const TEXT_MAX: usize = 300;
/// A removed release's staged intent was retired after verifying no PR existed.
pub(crate) const RETIRED_BEFORE_PR: &str = "retired_before_pr";

/// One dispatch of a release workflow, stored before its request is sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dispatch {
    pub workflow: String,
    pub at: String,
}

/// FORGE-12's publication intent and progress, stored before the tag is pushed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Publication {
    pub id: String,
    pub tag: String,
    pub release_commit: String,
    pub stored_at: String,
    /// Stored before the owner's tag push is sent; a version is not superseded after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_push_started: Option<String>,
    /// When the tag was first read at R.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_confirmed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dispatches: Vec<Dispatch>,
    /// The successful runs found, a copy kept with the intent; no run depends on it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub taps: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    /// Alert keys already raised for this publication.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alerted: Vec<String>,
}

/// `HGL_BUILD/bump.<repo>` as FORGE-17 reads and writes it. Fields the bump journal keeps for
/// itself are carried through unchanged in `rest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionRecord {
    pub next: String,
    pub tag: String,
    /// M: the commit the version change landed as on the fork.
    #[serde(default)]
    pub landed: Option<String>,
    /// M's tree, carried with the request (FORGE-17).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// R: the release commit the tag goes on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_commit: Option<String>,
    #[serde(default)]
    pub done: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub superseded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<Publication>,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

impl VersionRecord {
    pub fn validate(&self) -> Result<()> {
        let token = |s: &str| !s.is_empty() && !s.chars().any(|c| c.is_control() || c == ' ');
        if !token(&self.next) || !crate::bump::valid_tag(&self.tag) {
            return Err(invalid("version record has an invalid version or tag"));
        }
        for sha in [&self.landed, &self.tree, &self.release_commit]
            .into_iter()
            .flatten()
        {
            hgl_ai_proto::check_head(sha)?;
        }
        if let Some(p) = &self.publication {
            hgl_ai_proto::check_head(&p.release_commit)?;
            if Some(&p.release_commit) != self.release_commit.as_ref() || p.tag != self.tag {
                return Err(invalid(
                    "version record's publication intent disagrees with its tag or R",
                ));
            }
        }
        Ok(())
    }
}

/// A run of a release workflow on the tag's ref at R, by push or by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseRun {
    pub id: u64,
    pub workflow: String,
    pub event: String,
    pub status: String,
    pub conclusion: Option<String>,
}

impl ReleaseRun {
    fn succeeded(&self) -> bool {
        self.status == "completed" && self.conclusion.as_deref() == Some("success")
    }

    fn finished(&self) -> bool {
        self.status == "completed"
    }
}

/// Proof of publication beside the successful run: asset digests and tap pull requests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublicationProof {
    pub assets: Vec<String>,
    pub taps: Vec<String>,
}

/// Checkpoint a verified tap intent or its exact readback in the same version CAS.
pub trait TapJournal: Send {
    fn save_tap(&mut self, key: String, value: Value) -> BoxFuture<'_, Result<()>>;
}

/// The public provider's entries a version publication needs (FORGE-2: results, not means).
pub trait VersionPublicPort: Send + Sync {
    /// Refuse a different release from the one this invocation is configured to publish.
    fn check_record(&self, _record: &VersionRecord) -> Result<()> {
        Ok(())
    }
    /// Recheck release blockers on the working forge before promotion.
    fn before_release_back<'a>(&'a self, _repo: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
    /// The login the provider's writes are authenticated as.
    fn login(&self) -> BoxFuture<'_, Result<String>>;
    /// Check prerequisites before requesting a release back or starting publication.
    fn preflight<'a>(
        &'a self,
        repo: &'a str,
        record: &'a VersionRecord,
    ) -> BoxFuture<'a, Result<()>>;
    /// The monitored release workflows.
    fn workflows(&self) -> Vec<String>;
    /// The commit `tag` names, if it exists.
    fn tag_commit<'a>(
        &'a self,
        repo: &'a str,
        tag: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>>>;
    /// Check the publication targets and tag workflows at R before recording a push.
    fn preflight_tag<'a>(
        &'a self,
        repo: &'a str,
        record: &'a VersionRecord,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<()>>;
    /// The owner's authorised step: create `tag` at `commit`, never replacing one.
    fn push_tag<'a>(
        &'a self,
        repo: &'a str,
        tag: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<()>>;
    /// Every run of the monitored workflows on the tag's ref at `commit`, any event.
    fn release_runs<'a>(
        &'a self,
        repo: &'a str,
        tag: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ReleaseRun>>>;
    /// Start `workflow` on the tag's ref, carrying the intent's id and R.
    fn dispatch_release<'a>(
        &'a self,
        repo: &'a str,
        workflow: &'a str,
        tag: &'a str,
        intent: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<()>>;
    /// The release's assets and tap pull requests, verified at `commit`.
    fn verify_publication<'a>(
        &'a self,
        repo: &'a str,
        record: &'a VersionRecord,
        commit: &'a str,
        journal: &'a mut dyn TapJournal,
    ) -> BoxFuture<'a, Result<PublicationProof>>;
}

/// What one publication pass ended with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionOutcome {
    Published {
        tag: String,
        release_commit: String,
        proof: PublicationProof,
    },
    /// No confirmed release of M yet: run a release pass (FORGE-7's version path).
    NeedsReleaseBack(String),
    Waiting(String),
    /// Stopped and alerted; nothing was replaced.
    Stopped(String),
    Nothing(String),
}

/// Inputs of a publication pass or a supersession.
pub struct VersionOpts<'a> {
    pub repo: &'a str,
    /// The configured owner: only this login pushes the tag or supersedes.
    pub owner: &'a str,
    pub holder: &'a str,
    pub branch: &'a str,
    pub now: DateTime<Utc>,
}

fn clean(text: &str) -> String {
    let mut out: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if out.len() > TEXT_MAX {
        let mut cut = TEXT_MAX;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push('…');
    }
    out
}

fn since(t: &str, now: DateTime<Utc>) -> Result<Duration> {
    let at = DateTime::parse_from_rfc3339(t)
        .map_err(|_| invalid("version record holds an invalid time"))?
        .with_timezone(&Utc);
    Ok((now - at).to_std().unwrap_or_default())
}

fn publication_id(repo: &str, tag: &str, now: DateTime<Utc>) -> String {
    format!(
        "{}-{}-{}",
        repo,
        tag.replace(|c: char| !c.is_ascii_alphanumeric(), "-"),
        now.format("%Y%m%dT%H%M%SZ")
    )
}

struct State<'a> {
    store: &'a dyn ReleaseStore,
    alerts: &'a dyn ReleaseAlerts,
    repo: String,
    rec: VersionRecord,
    rev: u64,
}

/// Direct bumps hold the bump lease through the readback. Publication at R
/// instead shares the version CAS with other passes, including during the push.
pub(crate) struct VersionTapJournal<'a> {
    pub store: &'a dyn ReleaseStore,
    pub repo: &'a str,
    pub rec: &'a mut VersionRecord,
    pub rev: &'a mut u64,
}

impl TapJournal for VersionTapJournal<'_> {
    fn save_tap(&mut self, key: String, value: Value) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let mut next = self.rec.clone();
            next.rest.insert(key.clone(), value.clone());
            let mut rev = *self.rev;
            loop {
                match self.store.save_version(self.repo, &next, rev).await {
                    Ok(saved) => {
                        *self.rec = next;
                        *self.rev = saved;
                        return Ok(());
                    }
                    Err(conflict @ Error::Bus(hgl_ai_bus::BusError::Conflict { .. }))
                        if value["confirmed"] == true =>
                    {
                        // Reapply only this exact readback. A competing pass may
                        // have re-saved the same intent and stopped before pushing.
                        let Some((latest, current)) = self.store.load_version(self.repo).await?
                        else {
                            return Err(conflict);
                        };
                        // The publication identity is (tag, R, id). Rebase only
                        // this confirmation onto the latest dispatch/run progress.
                        let same_publication = matches!(
                            (&self.rec.publication, &latest.publication),
                            (Some(ours), Some(theirs)) if ours.tag == theirs.tag
                                && ours.release_commit == theirs.release_commit
                                && ours.id == theirs.id
                        );
                        if current <= rev || latest.done || latest.superseded || !same_publication {
                            return Err(conflict);
                        }
                        if latest.rest.get(&key) == Some(&value) {
                            *self.rec = latest;
                            *self.rev = current;
                            return Ok(());
                        }
                        let mut pending = value.clone();
                        pending["confirmed"] = false.into();
                        if latest.rest.get(&key) != Some(&pending) {
                            return Err(conflict);
                        }
                        next = latest;
                        next.rest.insert(key.clone(), value.clone());
                        rev = current;
                    }
                    Err(e) => return Err(e),
                }
            }
        })
    }
}

impl State<'_> {
    async fn save(&mut self) -> Result<()> {
        self.rev = self
            .store
            .save_version(&self.repo, &self.rec, self.rev)
            .await?;
        Ok(())
    }

    fn publication(&mut self) -> &mut Publication {
        self.rec
            .publication
            .as_mut()
            .expect("the intent is stored first")
    }

    /// Use the same alert key at proof time and on the next pass.
    async fn tag_mismatch(&mut self, found: Option<String>) -> Result<VersionOutcome> {
        let intent = self.publication();
        let tag = &intent.tag;
        let r = short(&intent.release_commit);
        let (key, body) = match found {
            Some(c) => (
                format!("tag-elsewhere:{}", short(&c)),
                format!(
                    "tag {tag} names {}, not R {r}; it is not replaced",
                    short(&c)
                ),
            ),
            None => (
                "tag-removed".into(),
                format!("tag {tag} was removed after it was confirmed at R {r}; the owner decides"),
            ),
        };
        self.alert_once(&key, &body).await
    }

    /// Alert once per key: the sink deduplicates the stable id, the record keeps the key.
    async fn alert_once(&mut self, key: &str, body: &str) -> Result<VersionOutcome> {
        let body = clean(body);
        let known = self
            .rec
            .publication
            .as_ref()
            .is_some_and(|p| p.alerted.iter().any(|k| k == key));
        if !known {
            let alert = OwedAlert {
                id: format!("release-version.{}.{}.{key}", self.repo, self.rec.tag),
                key: key.into(),
                attempt: None,
                body: body.clone(),
                owed_at: None,
            };
            self.alerts
                .alert(&self.repo, &alert.id, &alert.body)
                .await?;
            if self.rec.publication.is_some() {
                self.publication().alerted.push(key.into());
                self.save().await?;
            }
        }
        Ok(VersionOutcome::Stopped(body))
    }
}

/// Remove the tag handoffs for `tag` from the release record, under the release lease.
async fn drop_handoffs(
    fork_port: &dyn ReleaseForgePort,
    store: &dyn ReleaseStore,
    repo: &str,
    holder: &str,
    keep: impl Fn(&TagHandoff) -> bool,
) -> Result<()> {
    let Some((rec, _)) = store.load_record(repo).await? else {
        return Ok(());
    };
    if rec.tag_handoffs.iter().all(&keep) {
        return Ok(());
    }
    let fork = fork_port.git_endpoint(repo)?;
    let lease = acquire_release_lease_waiting(store, repo, holder, Some(&fork), LEASE_WAIT).await?;
    let out = async {
        let (mut rec, rev) = store.load_record(repo).await?.unwrap_or_default();
        let before = rec.tag_handoffs.len();
        rec.tag_handoffs.retain(&keep);
        if rec.tag_handoffs.len() != before {
            lease.confirm("removing a consumed tag handoff").await?;
            store.save_record_fenced(repo, &rec, rev, &lease).await?;
        }
        Ok(())
    }
    .await;
    let _ = lease.release().await;
    out
}

/// One publication pass for the version recorded in `HGL_BUILD/bump.<repo>`. Safe to run
/// again at any point (PC-10).
pub async fn publish_pass(
    fork_port: &dyn ReleaseForgePort,
    public_port: &dyn ReleaseForgePort,
    store: &dyn ReleaseStore,
    port: &dyn VersionPublicPort,
    alerts: &dyn ReleaseAlerts,
    opts: &VersionOpts<'_>,
) -> Result<VersionOutcome> {
    crate::bump::check_repo(opts.repo)?;
    let repo = repo_key(opts.repo);
    let Some((rec, rev)) = store.load_version(&repo).await? else {
        return Ok(VersionOutcome::Nothing(format!(
            "no version release recorded for {repo}"
        )));
    };
    port.check_record(&rec)?;
    let tag = rec.tag.clone();
    if rec.superseded {
        drop_handoffs(fork_port, store, &repo, opts.holder, |h| h.tag != tag).await?;
        return Ok(VersionOutcome::Nothing(format!(
            "{} was superseded and is never published",
            rec.next
        )));
    }
    if rec.done && rec.rest.get("cancelled") == Some(&Value::Bool(true)) {
        return Ok(VersionOutcome::Nothing(format!(
            "{} was closed without merging",
            rec.next
        )));
    }
    if rec.done && rec.rest.get(RETIRED_BEFORE_PR) == Some(&Value::Bool(true)) {
        return Err(invalid(format!(
            "{} was retired before publication",
            rec.next
        )));
    }
    if rec.done {
        return Ok(VersionOutcome::Nothing(format!(
            "{} is already published",
            rec.next
        )));
    }
    let Some(m) = rec.landed.clone() else {
        return Ok(VersionOutcome::Waiting(format!(
            "the version change for {tag} has not landed"
        )));
    };
    let mut st = State {
        store,
        alerts,
        repo: repo.clone(),
        rec,
        rev,
    };

    port.preflight(&repo, &st.rec).await?;

    // M's tree, carried with the request.
    if st.rec.tree.is_none() {
        let ws = ReleaseWorkspace::new().await?;
        let fork = fork_port.git_endpoint(&repo)?;
        let main = ws
            .fetch_branch(&fork, opts.branch, "refs/remotes/fork/main")
            .await?
            .ok_or_else(|| invalid(format!("the fork of {repo} has no {}", opts.branch)))?;
        if !ws.commit_exists(&m).await? || !ws.is_ancestor(&m, &main).await? {
            return st
                .alert_once(
                    "m-not-on-fork",
                    &format!(
                        "FORGE-17: version commit {} of {tag} is not on the fork's {}",
                        short(&m),
                        opts.branch
                    ),
                )
                .await;
        }
        st.rec.tree = Some(ws.tree_of(&m).await?);
        st.save().await?;
    }
    let tree = st.rec.tree.clone().expect("stored above");

    // R, from the confirmed release's handoff; its tree must be M's.
    if st.rec.release_commit.is_none() {
        let (release, _) = store.load_record(&repo).await?.unwrap_or_default();
        let Some(handoff) = release
            .tag_handoffs
            .iter()
            .find(|h| h.tag == tag && h.fork_commit == m)
            .cloned()
        else {
            // A release confirmed without the tag already holds M (it landed before the bump
            // recorded it): the tag cannot be bound to a release of M, so the owner decides.
            if let Some(c) = &release.confirmed {
                let ws = ReleaseWorkspace::new().await?;
                let fork = fork_port.git_endpoint(&repo)?;
                ws.fetch_branch(&fork, opts.branch, "refs/remotes/fork/main")
                    .await?;
                if ws.commit_exists(&c.fork_commit).await?
                    && ws.is_ancestor(&m, &c.fork_commit).await?
                {
                    return st
                        .alert_once(
                            "m-released-untagged",
                            &format!(
                                "FORGE-17: version commit {} of {tag} was released untagged by {}; nothing is tagged. The owner supersedes it",
                                short(&m),
                                short(&c.release_commit)
                            ),
                        )
                        .await;
                }
            }
            port.before_release_back(&repo).await?;
            return Ok(VersionOutcome::NeedsReleaseBack(format!(
                "{tag} waits for a confirmed release of {}",
                short(&m)
            )));
        };
        let r = handoff.release_commit.clone();
        let ws = ReleaseWorkspace::new().await?;
        let public = public_port.git_endpoint(&repo)?;
        let main = ws
            .fetch_branch(&public, opts.branch, "refs/remotes/public/main")
            .await?
            .ok_or_else(|| invalid(format!("the public {repo} has no {}", opts.branch)))?;
        let contained = ws.commit_exists(&r).await? && ws.is_ancestor(&r, &main).await?;
        if !contained
            || ws.tree_of(&r).await? != tree
            || ws.fork_commit_trailers(&r).await? != [m.as_str()]
        {
            return st
                .alert_once(
                    "r-mismatch",
                    &format!(
                        "FORGE-17: release commit {} for {tag} is not in the public {} with M {}'s tree; nothing is tagged",
                        short(&r),
                        opts.branch,
                        short(&m)
                    ),
                )
                .await;
        }
        st.rec.release_commit = Some(r);
        st.save().await?;
    }
    let r = st.rec.release_commit.clone().expect("stored above");
    drop_handoffs(fork_port, store, &repo, opts.holder, |h| h.tag != tag).await?;

    // FORGE-12: the intent before the tag.
    if st.rec.publication.is_none() {
        st.rec.publication = Some(Publication {
            id: publication_id(&repo, &tag, opts.now),
            tag: tag.clone(),
            release_commit: r.clone(),
            stored_at: opts.now.to_rfc3339(),
            tag_push_started: None,
            tag_confirmed_at: None,
            dispatches: Vec::new(),
            runs: Vec::new(),
            assets: Vec::new(),
            taps: Vec::new(),
            published_at: None,
            alerted: Vec::new(),
        });
        st.save().await?;
    }

    // The tag: the owner's create-only push at R.
    match port.tag_commit(&repo, &tag).await? {
        Some(c) if c == r => {}
        None if st.publication().tag_confirmed_at.is_none() => {
            let login = port.login().await?;
            if !login.eq_ignore_ascii_case(opts.owner) {
                return Err(invalid(
                    "FORGE-17: the tag push is the owner's authorised step; run it with the owner's credential",
                ));
            }
            port.preflight_tag(&repo, &st.rec, &r).await?;
            if st.publication().tag_push_started.is_none() {
                st.publication().tag_push_started = Some(opts.now.to_rfc3339());
                st.save().await?;
            }
            port.push_tag(&repo, &tag, &r).await?;
            match port.tag_commit(&repo, &tag).await? {
                Some(c) if c == r => {}
                _ => {
                    return Ok(VersionOutcome::Waiting(format!(
                        "tag {tag} is not yet visible at R {}",
                        short(&r)
                    )));
                }
            }
        }
        other => return st.tag_mismatch(other).await,
    }
    if st.publication().tag_confirmed_at.is_none() {
        st.publication().tag_confirmed_at = Some(opts.now.to_rfc3339());
        st.save().await?;
    }

    // The runs on the tag's ref at R: adopt any; dispatch only after RUN_WAIT with none.
    let runs = port.release_runs(&repo, &tag, &r).await?;
    let mut pending = Vec::new();
    for workflow in port.workflows() {
        let mine: Vec<&ReleaseRun> = runs.iter().filter(|x| x.workflow == workflow).collect();
        if let Some(ok) = mine.iter().find(|x| x.succeeded()) {
            if !st.publication().runs.contains(&ok.id) {
                st.publication().runs.push(ok.id);
                st.save().await?;
            }
            continue;
        }
        if mine.iter().any(|x| !x.finished()) {
            pending.push(format!("{workflow} running"));
            continue;
        }
        if let Some(last) = mine.iter().map(|x| x.id).max() {
            return st
                .alert_once(
                    &format!("run-failed:{last}"),
                    &format!(
                        "release workflow {workflow} for {tag} at R {} ended without success (run {last}); re-run its failed jobs and the next pass adopts it",
                        short(&r)
                    ),
                )
                .await;
        }
        let p = st.publication().clone();
        let sent = p
            .dispatches
            .iter()
            .filter(|d| d.workflow == workflow)
            .count();
        let quiet_since = p
            .dispatches
            .iter()
            .rev()
            .find(|d| d.workflow == workflow)
            .map(|d| d.at.clone())
            .or(p.tag_confirmed_at)
            .expect("the tag is confirmed above");
        if since(&quiet_since, opts.now)? < RUN_WAIT {
            pending.push(format!("{workflow}: no run yet"));
            continue;
        }
        if sent >= MAX_DISPATCHES {
            return st
                .alert_once(
                    &format!("no-run:{workflow}"),
                    &format!(
                        "release workflow {workflow} shows no run on {tag} at R {} after {sent} dispatches",
                        short(&r)
                    ),
                )
                .await;
        }
        st.publication().dispatches.push(Dispatch {
            workflow: workflow.clone(),
            at: opts.now.to_rfc3339(),
        });
        st.save().await?;
        // A lost answer is covered by the stored time: the runs are listed for RUN_WAIT before
        // another dispatch, so a run that started unseen is adopted.
        let _ = port
            .dispatch_release(&repo, &workflow, &tag, &p.id, &r)
            .await;
        pending.push(format!("{workflow}: dispatched"));
    }
    if !pending.is_empty() {
        return Ok(VersionOutcome::Waiting(clean(&format!(
            "{tag} at R {}: {}",
            short(&r),
            pending.join(", ")
        ))));
    }

    // Proof of publication: the assets and the tap pull request, verified at R.
    let snapshot = st.rec.clone();
    let mut journal = VersionTapJournal {
        store,
        repo: &repo,
        rec: &mut st.rec,
        rev: &mut st.rev,
    };
    let proof = match port
        .verify_publication(&repo, &snapshot, &r, &mut journal)
        .await
    {
        Ok(proof) => proof,
        Err(e @ (Error::Invalid(_) | Error::Unsupported(_))) => {
            return st
                .alert_once(
                    "verify",
                    &format!("{tag} at R {}: publication not verified: {e}", short(&r)),
                )
                .await;
        }
        Err(e) => return Err(e),
    };
    // The tag can move or disappear while assets and tap pull requests are verified.
    match port.tag_commit(&repo, &tag).await? {
        Some(c) if c == r => {}
        other => return st.tag_mismatch(other).await,
    }
    let p = st.publication();
    p.assets = proof.assets.clone();
    p.taps = proof.taps.clone();
    p.published_at = Some(opts.now.to_rfc3339());
    st.rec.done = true;
    st.save().await?;
    Ok(VersionOutcome::Published {
        tag,
        release_commit: r,
        proof,
    })
}

/// `gh release supersede REPO VERSION` (FORGE-17): the owner records a version that cannot
/// pass as never published. Nothing is tagged for it and the bar on M is lifted.
pub async fn supersede(
    fork_port: &dyn ReleaseForgePort,
    store: &dyn ReleaseStore,
    port: &dyn VersionPublicPort,
    opts: &VersionOpts<'_>,
    version: &str,
) -> Result<VersionRecord> {
    crate::bump::check_repo(opts.repo)?;
    let repo = repo_key(opts.repo);
    // PC-12: the provider authenticates the caller; only the configured owner may supersede.
    let login = port.login().await?;
    if opts.owner.is_empty() || !login.eq_ignore_ascii_case(opts.owner) {
        return Err(invalid(
            "FORGE-17: only the owner supersedes a version; the request is refused",
        ));
    }
    let (mut rec, rev) = store
        .load_version(&repo)
        .await?
        .ok_or_else(|| invalid(format!("no version release recorded for {repo}")))?;
    if rec.next != version {
        return Err(invalid(format!(
            "the recorded version release of {repo} is {}, not {}",
            clean(&rec.next),
            clean(version)
        )));
    }
    if !rec.superseded {
        if rec.done {
            return Err(invalid(format!("{version} is already finished")));
        }
        // Before landing, main and tags still yield this same number on the next bump.
        if rec.landed.is_none() {
            return Err(invalid(format!(
                "{version} has not landed and cannot be superseded"
            )));
        }
        if rec
            .publication
            .as_ref()
            .is_some_and(|p| p.tag_push_started.is_some() || p.tag_confirmed_at.is_some())
        {
            return Err(invalid(format!(
                "the tag push for {} has started; a tagged version is not superseded",
                rec.tag
            )));
        }
        if port.tag_commit(&repo, &rec.tag).await?.is_some() {
            return Err(invalid(format!(
                "tag {} exists; a tagged version is not superseded",
                rec.tag
            )));
        }
        rec.superseded = true;
        rec.done = true;
        rec.superseded_at = Some(opts.now.to_rfc3339());
        rec.superseded_by = Some(login);
        // A publication pass that stored its tag push meanwhile wins the revision check.
        // Serialize supersession with the version check and promotion under
        // the release lease. The revision still fences a racing tag intent.
        let fork = fork_port.git_endpoint(&repo)?;
        let lease =
            acquire_release_lease_waiting(store, &repo, opts.holder, Some(&fork), LEASE_WAIT)
                .await?;
        let result = store.save_version_fenced(&repo, &rec, rev, &lease).await;
        let _ = lease.release().await;
        result?;
    }
    let tag = rec.tag.clone();
    drop_handoffs(fork_port, store, &repo, opts.holder, |h| h.tag != tag).await?;
    Ok(rec)
}
