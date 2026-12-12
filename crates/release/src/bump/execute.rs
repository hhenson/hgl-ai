//! One owner-authorised release per repository. The hub checkpoints intent before
//! publishing refs, and retries reconcile refs, PRs and status events by identity.
use chrono::Utc;
use hgl_ai_bus::Bus;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

use super::{
    BumpRepo, PlanOpts, Release, TargetIdentity, config::TriggerKind, files, get, plan_snapshot,
    publish,
};
use crate::{
    Error, Result, Settings,
    exec::{self, Gh},
    forge::ForgeProvider,
    guard::Guard,
    invalid,
    release::{self, LockAcquire, ReleaseLock},
};

/// Reads delegated landing progress and `landed.log` from the hub for [`execute`].
pub trait LandingProgress {
    /// Head of an active landing record for `repo#pr`, if one exists (`HGL_STATE/landing.<repo>.<pr>`).
    fn active_landing_head<'a>(
        &'a self,
        bus: &'a Bus,
        repo: &'a str,
        pr: u64,
    ) -> impl std::future::Future<Output = Result<Option<String>>> + Send + 'a;

    /// Merge commits recorded in `landed.log` for `repo#pr`, oldest first.
    fn logged_merges<'a>(
        &'a self,
        bus: &'a Bus,
        repo: &'a str,
        pr: u64,
    ) -> impl std::future::Future<Output = Result<Vec<String>>> + Send + 'a;
}

/// Flow-crate hooks supplied to [`execute`].
pub struct Hooks<'a, L, P, R, F> {
    pub locks: &'a L,
    pub progress: &'a P,
    pub request_review: R,
    pub land: F,
}

impl<'a, L, P, R, F> Hooks<'a, L, P, R, F> {
    pub fn new(locks: &'a L, progress: &'a P, request_review: R, land: F) -> Self
    where
        R: AsyncFn(Guard<'_>, u64, &str) -> Result<()>,
        F: AsyncFn(u64, &str) -> Result<bool>,
    {
        Self {
            locks,
            progress,
            request_review,
            land,
        }
    }
}

struct Author<'a, G> {
    gh: &'a G,
    login: String,
}

pub struct Execution<'a> {
    pub plan: PlanOpts<'a>,
    pub interval: Duration,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub repo: String,
    pub release: String,
    pub version: String,
    pub tag: String,
    pub commit: String,
    pub pr: u64,
    pub assets: Vec<String>,
    pub taps: Vec<String>,
}
impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Released {}:{} {} from #{} at {} (tag {}).",
            self.repo, self.release, self.version, self.pr, self.commit, self.tag
        )?;
        for asset in &self.assets {
            write!(f, "\n{asset}")?;
        }
        for tap in &self.taps {
            write!(f, "\n{tap}")?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Record {
    pub name: String,
    pub base: String,
    pub current: String,
    pub next: String,
    pub tag: String,
    #[serde(default)]
    target: Option<TargetIdentity>,
    revision: u64,
    created: String,
    pub(super) merge_targets: Vec<String>,
    head: Option<String>,
    pr: Option<u64>,
    landed: Option<String>,
    tag_intent: bool,
    tagged: bool,
    status_after: Option<u64>,
    report: Option<Report>,
    done: bool,
    /// FORGE-17's fields (M's tree, R, the publication intent, supersession), kept as written.
    #[serde(flatten, default)]
    extra: serde_json::Map<String, Value>,
}
impl Record {
    fn branch(&self) -> String {
        format!("release-bump/{}/{}/{}", self.name, self.next, self.base)
    }

    fn target_matches(&self, target: &BumpRepo, s: &Settings) -> bool {
        match &self.target {
            Some(recorded) => {
                let expected = target.identity();
                recorded.provider == expected.provider
                    && recorded.profile_id == expected.profile_id
                    && recorded.api_base.eq_ignore_ascii_case(&expected.api_base)
                    && recorded.web_base.eq_ignore_ascii_case(&expected.web_base)
                    && recorded.owner.eq_ignore_ascii_case(&expected.owner)
                    && recorded.repo.eq_ignore_ascii_case(&expected.repo)
            }
            // Legacy records predating named profiles belong strictly to the legacy default GitHub profile.
            None => {
                target.resolved.legacy_github
                    && target.resolved.provider == ForgeProvider::Github
                    && target.resolved.is_default_github_api()
                    && target.owner().eq_ignore_ascii_case(&s.owner)
            }
        }
    }

    /// The fields publication checks read, for a version FORGE-17 publishes at R.
    pub(super) fn for_publication(release: &Release, repo: &str, next: &str, tag: &str) -> Self {
        Record {
            name: release.name(repo).into(),
            base: String::new(),
            current: String::new(),
            next: next.into(),
            tag: tag.into(),
            target: None,
            revision: 0,
            created: String::new(),
            merge_targets: release
                .targets
                .iter()
                .filter_map(|target| match target {
                    super::Target::HomebrewTap {
                        name, merge: true, ..
                    } => Some(name.clone()),
                    _ => None,
                })
                .collect(),
            head: None,
            pr: None,
            landed: None,
            tag_intent: false,
            tagged: false,
            status_after: None,
            report: None,
            done: false,
            extra: serde_json::Map::new(),
        }
    }
}

/// A repository released back from the fork (FORGE-17): its tag goes on the release commit.
pub(crate) fn released_back(s: &Settings, repo: &str) -> bool {
    s.release_config
        .as_ref()
        .is_some_and(|c| c.repos.contains_key(&hgl_ai_proto::repo_key(repo)))
}

struct Journal<'a> {
    bus: &'a Bus,
    key: String,
    rev: u64,
}
impl Journal<'_> {
    async fn save(&mut self, record: &Record) -> Result<()> {
        let bytes =
            serde_json::to_vec(record).map_err(|_| invalid("cannot encode release progress"))?;
        self.rev = self.bus.build_update(&self.key, &bytes, self.rev).await?;
        Ok(())
    }
}

pub(super) fn sha(v: &Value) -> Result<&str> {
    v.as_str()
        .filter(|s| hgl_ai_proto::check_head(s).is_ok())
        .ok_or_else(|| invalid("GitHub returned an invalid commit or tree ID"))
}

pub(super) async fn lookup<G: Gh>(gh: &G, path: &str) -> Result<Option<Value>> {
    match gh.read_bounded(path, false, 1 << 20).await {
        Ok(s) => serde_json::from_str(&s)
            .map(Some)
            .map_err(|_| invalid("invalid GitHub response during release")),
        Err(Error::BoundedReadNotFound) => Ok(None),
        Err(e) => Err(crate::redacted_gh_error(
            "could not read GitHub release state",
        )(e)),
    }
}

/// Keep arbitrary GitHub diagnostics and response bodies out of status and error output.
pub(super) async fn write<G: Gh>(
    gh: &G,
    guard: Guard<'_>,
    method: &str,
    path: &str,
    body: Value,
    step: &'static str,
) -> Result<Value> {
    guard.check(step).await?;
    exec::write_json(gh, method, path, &body)
        .await
        .map_err(crate::redacted_gh_error(step))
}

pub(super) async fn owner<G: Gh>(gh: &G, target: &BumpRepo) -> Result<()> {
    let user: Value = get(gh, &target.user_endpoint(), 16 << 10).await?;
    if !user["login"]
        .as_str()
        .is_some_and(|u| u.eq_ignore_ascii_case(target.owner()))
    {
        return Err(invalid(
            "release execution requires the configured owner's GitHub login",
        ));
    }
    Ok(())
}

pub fn allowed_bump_author(login: &str, repo: &str, s: &Settings) -> bool {
    allowed_bump_author_for(login, s.owner_for(repo), s)
}

fn allowed_bump_author_for(login: &str, owner: &str, s: &Settings) -> bool {
    !login.is_empty()
        && !login.eq_ignore_ascii_case(owner)
        && s.note_authors.iter().any(|a| a.eq_ignore_ascii_case(login))
}

fn check_bound_token<G: Gh>(gh: &G, target_host: &str, role: &str) -> Result<()> {
    if gh.git_read_token().is_some() {
        match gh.token_host() {
            Some(bound) if bound.eq_ignore_ascii_case(target_host) => {}
            Some(bound) => {
                return Err(Error::Auth(format!(
                    "pinned {role} GitHub credential for {bound} cannot be used for {target_host}"
                )));
            }
            None => {
                return Err(Error::Auth(format!(
                    "explicit {role} GitHub credential must be bound to {target_host}"
                )));
            }
        }
    }
    Ok(())
}

pub async fn execute<G: Gh, L: LockAcquire, P: LandingProgress>(
    gh: &G,
    fleet: &G,
    s: &Settings,
    bus: &Bus,
    opts: Execution<'_>,
    hooks: Hooks<
        '_,
        L,
        P,
        impl AsyncFn(Guard<'_>, u64, &str) -> Result<()>,
        impl AsyncFn(u64, &str) -> Result<bool>,
    >,
) -> Result<Report> {
    let repo = opts.plan.repo;
    super::check_repo(repo)?;
    if !s.repos.iter().any(|r| r.eq_ignore_ascii_case(repo)) {
        return Err(invalid(
            "release repository is not configured in this fleet",
        ));
    }
    let target = BumpRepo::resolve(s, repo)?;
    check_bound_token(gh, target.host(), "owner")?;
    check_bound_token(fleet, target.host(), "fleet")?;
    Guard::new(Some(bus), None)
        .check("authenticating release owner")
        .await?;
    owner(gh, &target).await?;
    let user: Value = get(fleet, &target.user_endpoint(), 16 << 10).await?;
    let login = user["login"]
        .as_str()
        .filter(|u| allowed_bump_author_for(u, target.owner(), s))
        .ok_or_else(|| {
            invalid("github.token_file must authenticate a non-owner fleet login listed in github.note_authors")
        })?;
    let lock = hooks
        .locks
        .acquire_named(
            bus,
            s,
            &format!("lock.bump.{repo}"),
            "release",
            Duration::ZERO,
        )
        .await?;
    let guard = Guard::new(Some(bus), Some(&lock));
    let checked = crate::guard::Checked::new(gh, guard);
    let fleet = crate::guard::Checked::new(fleet, guard);
    let author = Author {
        gh: &fleet,
        login: login.to_owned(),
    };
    let result = Box::pin(run(&checked, &author, &target, s, bus, guard, opts, hooks)).await;
    lock.release().await;
    result
}

#[allow(clippy::too_many_arguments)]
async fn run<G: Gh, L: LockAcquire, P: LandingProgress>(
    gh: &G,
    author: &Author<'_, G>,
    target: &BumpRepo,
    s: &Settings,
    bus: &Bus,
    guard: Guard<'_>,
    opts: Execution<'_>,
    hooks: Hooks<
        '_,
        L,
        P,
        impl AsyncFn(Guard<'_>, u64, &str) -> Result<()>,
        impl AsyncFn(u64, &str) -> Result<bool>,
    >,
) -> Result<Report> {
    let req = opts.plan;
    let configuration_revision = req.revision;
    let repo = req.repo;
    let release = req.release;
    if !matches!(release.trigger.kind, TriggerKind::Tag) || release.trigger.workflows.is_empty() {
        return Err(invalid(
            "execution supports tag triggers with monitored workflows, GitHub assets and workflow-created tap pull requests",
        ));
    }
    let full = target.full();
    let api = target.api();
    guard.check("starting the release").await?;
    let mut journal = Journal {
        bus,
        key: format!("bump.{repo}"),
        rev: 0,
    };
    let latest = target.main_head(gh).await?;
    let mut saved = match bus.build_get(&journal.key).await? {
        Some(entry) => {
            journal.rev = entry.revision;
            Some(
                serde_json::from_slice::<Record>(&entry.value)
                    .map_err(|_| invalid("invalid release progress on hub"))?,
            )
        }
        None => None,
    };
    let name = release.name(repo);
    if !super::config::component(name) {
        return Err(invalid("release name cannot form a safe version branch"));
    }
    if let Some(r) = &saved
        && !r.target_matches(target, s)
    {
        if !r.done {
            return Err(invalid(
                "an unfinished release belongs to a different forge profile or repository",
            ));
        }
        // Never return a prior profile's completed report/URLs as a release on the new profile.
        saved = None;
    }
    if let Some(r) = &saved
        && r.done
        && r.name == name
        && let Some(report) = &r.report
        && report.commit == latest
    {
        return Ok(report.clone());
    }
    // A closed unmerged PR stays closed. Once its base is stale a fresh plan
    // uses a different branch. A merged PR always resumes publication.
    if let Some(r) = &saved
        && !r.done
        && r.name == name
        && r.base != latest
        && r.landed.is_none()
    {
        let stale = if let Some(pr) = r.pr {
            let pull: Value = get(gh, &format!("{api}/pulls/{pr}"), 1 << 20).await?;
            check_pull(
                &pull,
                &full,
                &r.branch(),
                r.head.as_deref().unwrap_or(""),
                &author.login,
            )?;
            pull["state"] == "closed" && pull["merged"] == false
        } else if r.head.is_some() {
            let pulls: Vec<Value> = get(
                gh,
                &format!(
                    "{api}/pulls?state=all&base=main&head={}:{}&per_page=2",
                    target.owner(),
                    r.branch()
                ),
                1 << 20,
            )
            .await?;
            match pulls.as_slice() {
                [] => true,
                [p] => {
                    check_pull(
                        p,
                        &full,
                        &r.branch(),
                        r.head.as_deref().unwrap_or(""),
                        &author.login,
                    )?;
                    let n = p["number"]
                        .as_u64()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| invalid("invalid existing bump PR"))?;
                    // GitHub lists merged_at on summaries. Only an explicit null
                    // confirms that a closed PR can be discarded before replanning.
                    if p["state"] == "closed" && p.get("merged_at") == Some(&Value::Null) {
                        true
                    } else {
                        let record = saved.as_mut().unwrap();
                        record.pr = Some(n);
                        journal.save(record).await?;
                        false
                    }
                }
                _ => return Err(invalid("ambiguous prior bump PR")),
            }
        } else {
            true
        };
        if stale {
            saved = None;
        }
    }
    let (mut r, resumed) = if let Some(r) = saved.filter(|r| !r.done) {
        if r.name != name || (r.revision != req.revision && !r.tag_intent && r.report.is_none()) {
            return Err(invalid(
                "an unfinished release requires its original named configuration and revision",
            ));
        }
        if let Some(merge) = req.merge
            && !r.merge_targets.iter().any(|m| m == merge)
        {
            return Err(invalid(
                "tap merge choice differs from the recorded release",
            ));
        }
        (r, true)
    } else {
        let plan = plan_snapshot(gh, s, req).await?;
        let r = Record {
            name: name.into(),
            base: plan.main,
            current: plan.current,
            next: plan.next,
            tag: plan.tag,
            target: Some(target.identity()),
            revision: plan.config_revision,
            created: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            merge_targets: plan.merge_targets.into_iter().map(str::to_owned).collect(),
            head: None,
            pr: None,
            landed: None,
            tag_intent: false,
            tagged: false,
            status_after: None,
            report: None,
            done: false,
            extra: serde_json::Map::new(),
        };
        let active = bus
            .build_get(&release::config_key(repo))
            .await?
            .ok_or_else(|| invalid("release configuration missing"))?;
        if active.revision != r.revision
            || active.value
                != super::file_contents(gh, &api, &r.base, "release.toml")
                    .await?
                    .as_bytes()
        {
            return Err(invalid(
                "active release configuration differs from release.toml at current main",
            ));
        }
        publish::validate_targets(gh, target, s, release, &r, &r.base).await?;
        publish::preflight(gh, &api, release, &r.base).await?;
        guard.check("saving release intent").await?;
        journal.save(&r).await?;
        (r, false)
    };
    if r.report.is_none() {
        let pinned_config;
        let release = if r.revision != configuration_revision {
            let text = super::file_contents(gh, &api, &r.base, "release.toml").await?;
            pinned_config = release::Config::parse(repo, &text)?;
            let release::Entry::Sources(original) = pinned_config.select(repo, Some(&r.name))?
            else {
                return Err(invalid("missing recorded release sources"));
            };
            original
        } else {
            release
        };
        if resumed {
            publish::validate_targets(
                gh,
                target,
                s,
                release,
                &r,
                r.landed.as_deref().unwrap_or(&r.base),
            )
            .await?;
        }
        let pr = prepare(author, target, guard, &mut journal, &mut r, repo, release).await?;
        let operation = Operation {
            gh,
            author: &author.login,
            target,
            s,
            bus,
            guard,
            release,
            repo,
            full: &full,
            api: &api,
            interval: opts.interval,
        };
        let merged = operation
            .await_landing(
                &mut journal,
                &mut r,
                pr,
                hooks.progress,
                hooks.request_review,
                hooks.land,
            )
            .await?;
        r.report = Some(
            operation
                .publish(&mut journal, &mut r, pr, merged, hooks.locks)
                .await?,
        );
        r.status_after = Some(
            bus.owner_event_last(&hgl_ai_owner::event::status_subject())
                .await?
                .map_or(0, |m| m.seq),
        );
        journal.save(&r).await?;
    }
    let report = r
        .report
        .as_ref()
        .ok_or_else(|| invalid("missing release report"))?;
    guard.check("publishing release status").await?;
    status_once(
        bus,
        s,
        &report.to_string(),
        r.status_after
            .ok_or_else(|| invalid("missing release status checkpoint"))?,
    )
    .await?;
    let report = report.clone();
    r.done = true;
    journal.save(&r).await?;
    Ok(report)
}

struct Operation<'a, G> {
    gh: &'a G,
    author: &'a str,
    target: &'a BumpRepo,
    s: &'a Settings,
    bus: &'a Bus,
    guard: Guard<'a>,
    release: &'a Release,
    repo: &'a str,
    full: &'a str,
    api: &'a str,
    interval: Duration,
}

impl<G: Gh> Operation<'_, G> {
    fn deadline(&self) -> Result<tokio::time::Instant> {
        hgl_ai_config::parse_duration(&self.release.trigger.timeout)
            .and_then(|d| tokio::time::Instant::now().checked_add(d))
            .ok_or_else(|| invalid("invalid release timeout"))
    }

    async fn await_landing<P: LandingProgress>(
        &self,
        journal: &mut Journal<'_>,
        r: &mut Record,
        pr: u64,
        progress: &P,
        request_review: impl AsyncFn(Guard<'_>, u64, &str) -> Result<()>,
        land: impl AsyncFn(u64, &str) -> Result<bool>,
    ) -> Result<String> {
        let Self {
            gh,
            target,
            bus,
            guard,
            repo,
            full,
            api,
            ..
        } = *self;
        let deadline = self.deadline()?;
        let head = r
            .head
            .as_deref()
            .ok_or_else(|| invalid("missing planned bump commit"))?;
        loop {
            let pull: Value = get(gh, &format!("{api}/pulls/{pr}"), 1 << 20).await?;
            check_pull(&pull, full, &r.branch(), head, self.author)?;
            if pull["merged"] == true {
                let merged = sha(&pull["merge_commit_sha"])?.to_string();
                let commit: Value =
                    get(gh, &format!("{api}/git/commits/{merged}"), 1 << 20).await?;
                let bump: Value = get(gh, &format!("{api}/git/commits/{head}"), 1 << 20).await?;
                if commit["parents"][0]["sha"] != r.base
                    || commit["tree"]["sha"] != sha(&bump["tree"]["sha"])?
                {
                    return Err(invalid(
                        "landed commit differs from the approved version-only tree or base; tag refused",
                    ));
                }
                if r.landed.as_deref() != Some(&merged) {
                    if let Some(active_head) = progress.active_landing_head(bus, repo, pr).await? {
                        if active_head != head {
                            return Err(invalid("landing record names another bump head"));
                        }
                        guard.check("finishing delegated landing").await?;
                        land(pr, head).await?;
                        wait(
                            deadline,
                            self.interval,
                            "delegated landing still incomplete; rerun gh bump",
                        )
                        .await?;
                        continue;
                    }
                    if progress.logged_merges(bus, repo, pr).await? != [merged.as_str()] {
                        return Err(invalid(
                            "missing delegated landing for the merged bump PR; tag refused",
                        ));
                    }
                    r.landed = Some(merged.clone());
                    journal.save(r).await?;
                }
                return Ok(merged);
            }
            if pull["state"] != "open" {
                return Err(invalid("bump PR closed without merging; tag refused"));
            }
            fresh(gh, target, r, bus, repo).await?;
            guard.check("requesting bump review").await?;
            request_review(guard, pr, head)
                .await
                .map_err(crate::redacted_gh_error(
                    "could not request the exact-head bot review",
                ))?;
            let pull: Value = get(gh, &format!("{api}/pulls/{pr}"), 1 << 20).await?;
            check_pull(&pull, full, &r.branch(), head, self.author)?;
            if pull["merged"] == true {
                continue;
            }
            fresh(gh, target, r, bus, repo).await?;
            // Apply the minimum only when absent; respect any higher review tier.
            if pull["labels"].as_array().is_some_and(|l| {
                !l.iter()
                    .any(|v| matches!(v["name"].as_str(), Some("tier-1" | "tier-2" | "tier-3")))
            }) {
                write(
                    gh,
                    guard,
                    "POST",
                    &format!("{api}/issues/{pr}/labels"),
                    json!({"labels":["tier-1"]}),
                    "applying bump review tier",
                )
                .await?;
            }
            guard.check("delegating the bump landing").await?;
            if !land(pr, head).await? {
                wait(
                    deadline,
                    self.interval,
                    "bump PR still needs the landing gate; rerun gh bump to resume",
                )
                .await?;
            } else if tokio::time::Instant::now() >= deadline {
                return Err(invalid("timed out confirming bump landing; rerun gh bump"));
            }
        }
    }

    async fn publish<L: LockAcquire>(
        &self,
        journal: &mut Journal<'_>,
        r: &mut Record,
        pr: u64,
        merged: String,
        locks: &L,
    ) -> Result<Report> {
        let Self {
            gh,
            target,
            s,
            bus,
            guard,
            release,
            repo,
            api,
            ..
        } = *self;
        if released_back(s, repo) {
            // FORGE-17: the merge commit is M on the fork; the tag goes on R once it is public.
            return Err(invalid(format!(
                "{repo} is released back: the version change landed as {}; tag and publish it at the release commit with `hgl-ai gh release publish {repo}`",
                crate::short(&merged)
            )));
        }
        let deadline = self.deadline()?;
        let tag_lock = locks
            .acquire_landing(bus, s, repo, "release tag and workflows", Duration::ZERO)
            .await?;
        let release_guard = Guard::new(Some(bus), Some(&tag_lock));
        let result = async {
            guard.check("authorising the release tag").await?;
            let refpath = format!("{api}/git/ref/tags/{}", r.tag);
            let current_tag = lookup(gh, &refpath).await?;
            if current_tag.is_some() && !r.tag_intent {
                return Err(invalid(
                    "tag already exists before owner-authorised push; tag refused",
                ));
            }
            if current_tag.is_none() {
                if r.tagged {
                    return Err(invalid(
                        "published tag was removed; owner intervention is required",
                    ));
                }
                let tip = target.main_head(gh).await?;
                if tip != merged {
                    let ancestry: Value = get(
                        gh,
                        &format!("{api}/compare/{merged}...{tip}?per_page=1"),
                        4 << 20,
                    )
                    .await?;
                    if ancestry["status"] != "ahead"
                        || ancestry["merge_base_commit"]["sha"] != merged
                    {
                        return Err(invalid("bump landing is no longer on main; tag refused"));
                    }
                    for source in &release.version.sources {
                        if super::read_source(gh, api, &tip, source).await? != r.next {
                            return Err(invalid(
                                "main contains a different release version; tag refused",
                            ));
                        }
                    }
                }
                check_config(bus, repo, r.revision).await?;
                publish::validate_targets(gh, target, s, release, r, &merged).await?;
                publish::preflight(gh, api, release, &merged).await?;
                owner(gh, target).await?;
                if target.main_head(gh).await? != tip {
                    return Err(invalid("main advanced during tag preflight; tag refused"));
                }
                r.tag_intent = true;
                journal.save(r).await?;
                guard.check("pushing owner-authorised release tag").await?;
                release_guard
                    .check("pushing owner-authorised release tag")
                    .await?;
                gh.push_release_tag(&target.resolved, &r.tag, &merged, &tip, release_guard)
                    .await
                    .map_err(crate::redacted_gh_error(
                        "tag push failed; rerun gh bump to reconcile the ref",
                    ))?;
            }
            confirm_tag(gh, &refpath, &merged).await?;
            if !r.tagged {
                r.tagged = true;
                journal.save(r).await?;
            }
            publish::watch(gh, api, release, &r.tag, &merged, deadline, self.interval).await?;
            confirm_tag(gh, &refpath, &merged).await?;
            let (assets, taps) = publish::verify(
                gh,
                s,
                release_guard,
                release,
                target,
                r,
                &merged,
                deadline,
                self.interval,
            )
            .await?;
            confirm_tag(gh, &refpath, &merged).await?;
            Ok::<_, Error>(Report {
                repo: repo.into(),
                release: r.name.clone(),
                version: r.next.clone(),
                tag: r.tag.clone(),
                commit: merged,
                pr,
                assets,
                taps,
            })
        }
        .await;
        tag_lock.release().await;
        result
    }
}

pub(super) async fn wait(
    deadline: tokio::time::Instant,
    interval: Duration,
    why: &str,
) -> Result<()> {
    if tokio::time::Instant::now() >= deadline {
        return Err(invalid(why));
    }
    tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + interval)).await;
    Ok(())
}
async fn check_config(bus: &Bus, repo: &str, revision: u64) -> Result<()> {
    if bus
        .build_get(&release::config_key(repo))
        .await?
        .is_none_or(|e| e.revision != revision)
    {
        return Err(invalid(
            "active release configuration changed; release stopped",
        ));
    }
    Ok(())
}
async fn fresh<G: Gh>(gh: &G, target: &BumpRepo, r: &Record, bus: &Bus, repo: &str) -> Result<()> {
    check_config(bus, repo, r.revision).await?;
    if target.main_head(gh).await? != r.base {
        return Err(invalid(
            "main advanced before the bump landed; close the obsolete bump PR and rerun gh bump",
        ));
    }
    Ok(())
}
async fn confirm_tag<G: Gh>(gh: &G, path: &str, commit: &str) -> Result<()> {
    let tag = lookup(gh, path)
        .await?
        .ok_or_else(|| invalid("release tag is missing; rerun gh bump"))?;
    if tag["object"]["type"] != "commit" || tag["object"]["sha"] != commit {
        return Err(invalid(
            "release tag points elsewhere; refusing to replace it",
        ));
    }
    Ok(())
}
pub(super) fn check_pull(
    pr: &Value,
    full: &str,
    branch: &str,
    head: &str,
    author: &str,
) -> Result<()> {
    if !pr["user"]["login"]
        .as_str()
        .is_some_and(|u| u.eq_ignore_ascii_case(author))
        || pr["head"]["ref"] != branch
        || pr["head"]["sha"] != head
        || pr["base"]["ref"] != "main"
        || ![&pr["head"], &pr["base"]].iter().all(|v| {
            v["repo"]["full_name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(full))
        })
    {
        return Err(invalid(
            "PR author, repository, branch or exact head differs from the release intent",
        ));
    }
    Ok(())
}

async fn prepare<G: Gh>(
    author: &Author<'_, G>,
    target: &BumpRepo,
    guard: Guard<'_>,
    journal: &mut Journal<'_>,
    r: &mut Record,
    repo: &str,
    release: &Release,
) -> Result<u64> {
    if let Some(pr) = r.pr {
        return Ok(pr);
    }
    let gh = author.gh;
    let full = target.full();
    let api = target.api();
    fresh(gh, target, r, journal.bus, repo).await?;
    if r.head.is_none() {
        let base: Value = get(gh, &format!("{api}/git/commits/{}", r.base), 1 << 20).await?;
        let edits = files::edits(gh, &api, release, &r.base, &r.current, &r.next).await?;
        let tree = write(
            gh,
            guard,
            "POST",
            &format!("{api}/git/trees"),
            json!({"base_tree":sha(&base["tree"]["sha"])?,"tree":edits}),
            "creating version-only tree",
        )
        .await?;
        let identity = json!({"name":author.login,"email":format!("{}@users.noreply.github.com",author.login),"date":r.created});
        let commit=write(gh,guard,"POST",&format!("{api}/git/commits"),json!({"message":format!("Release {}",r.next),"tree":sha(&tree["sha"])?,"parents":[r.base],"author":identity,"committer":identity}),"creating version-only commit").await?;
        r.head = Some(sha(&commit["sha"])?.to_string());
        journal.save(r).await?;
    }
    let head = r.head.as_deref().unwrap();
    let branch = r.branch();
    let path = format!("{api}/git/ref/heads/{branch}");
    fresh(gh, target, r, journal.bus, repo).await?;
    if lookup(gh, &path).await?.is_none() {
        write(
            gh,
            guard,
            "POST",
            &format!("{api}/git/refs"),
            json!({"ref":format!("refs/heads/{branch}"),"sha":head}),
            "creating bump branch; rerun to reconcile",
        )
        .await?;
    }
    if lookup(gh, &path)
        .await?
        .is_none_or(|v| v["object"]["sha"] != head)
    {
        return Err(invalid("release branch already exists at another head"));
    }
    let pulls: Vec<Value> = get(
        gh,
        &format!(
            "{api}/pulls?state=all&base=main&head={}:{branch}&per_page=2",
            target.owner()
        ),
        1 << 20,
    )
    .await?;
    let pr = match pulls.as_slice() {
        [] => {
            fresh(gh, target, r, journal.bus, repo).await?;
            write(gh,guard,"POST",&format!("{api}/pulls"),json!({"title":format!("Release {}",r.next),"body":"Version-only release bump. The owner tags the verified landing.","head":branch,"base":"main"}),"opening bump PR; rerun to reconcile").await?
        }
        [one] => one.clone(),
        _ => return Err(invalid("ambiguous bump pull request")),
    };
    check_pull(&pr, &full, &branch, head, &author.login)?;
    let number = pr["number"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("invalid bump PR number"))?;
    r.pr = Some(number);
    journal.save(r).await?;
    Ok(number)
}

async fn status_once(bus: &Bus, s: &Settings, body: &str, mut cursor: u64) -> Result<()> {
    let subject = hgl_ai_owner::event::status_subject();
    let last = bus.owner_event_last(&subject).await?;
    let last_seq = last.as_ref().map_or(0, |m| m.seq);
    while cursor < last_seq {
        let m = bus
            .owner_event_next(&subject, cursor)
            .await?
            .ok_or_else(|| invalid("release status history unavailable"))?;
        if serde_json::from_slice::<hgl_ai_owner::Status>(&m.payload)
            .is_ok_and(|st| st.sender == s.controller && st.body == body)
        {
            return Ok(());
        }
        cursor = m.seq;
    }
    let checkpoint = last.and_then(|m| hgl_ai_owner::Status::checkpoint(&m.payload));
    hgl_ai_owner::status_post_after(bus, &s.controller, body, checkpoint, last_seq)
        .await
        .map_err(|_| invalid("could not commit release status; rerun gh bump"))?;
    Ok(())
}
