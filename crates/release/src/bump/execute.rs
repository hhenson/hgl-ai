//! One owner-authorised release per repository. The hub checkpoints intent before
//! publishing refs, and retries reconcile refs, PRs and status events by identity.
use chrono::Utc;
use hgl_ai_bus::{BuildEntry, Bus};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

use super::{
    BumpRepo, Plan, PlanOpts, Release, TargetIdentity, config::TriggerKind, get, plan_snapshot,
    publish,
};
use crate::{
    Error, Result, Settings,
    builds::{Fleet, Requests, Verdict},
    exec::{self, Gh},
    forge::{
        self, Adapter, BranchPulls, Fence, Forge, ForgeWrite, NewPullRequest, PullRequest,
        ResolvedRepo, bump::VersionChange,
    },
    guard::Guard,
    invalid,
    release::{self, LockAcquire, ReleaseLock},
    release_back::store::git_digest,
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
    forge: &'a Adapter<'a, G>,
    login: String,
    public: Option<Adapter<'a, G>>,
}

/// The fork never publishes a tag. The CLI hands its verified landing to release publish.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Released(Report),
    Landed { commit: String, tag: String },
}

pub struct Execution<'a> {
    pub repo: &'a str,
    pub name: Option<&'a str>,
    pub config: &'a release::Config,
    pub revision: u64,
    pub today: chrono::NaiveDate,
    pub part: Option<super::Part>,
    pub merge: Option<&'a str>,
    pub merge_tap: bool,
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

/// A superseded tag belongs to the public repository. Version numbers are
/// independent across named releases in that repository.
#[derive(Clone, Serialize, Deserialize)]
struct Supersession {
    public_target: Option<TargetIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    push_destination: Option<String>,
    name: String,
    version: String,
    tag: String,
}

impl Supersession {
    // Keep the exact clone pin for replay. Only the supersession check
    // compares effective Git destinations, independently of the API path.
    fn push_url(repo: &ResolvedRepo) -> Option<Url> {
        let url = forge::github::git::resolved_git_url(repo).ok()?;
        let url = url.trim_end_matches('/');
        Url::parse(url.strip_suffix(".git").unwrap_or(url)).ok()
    }

    fn same_push(&self, pin: &TargetIdentity, current: &Url) -> bool {
        if let Some(saved) = &self.push_destination {
            return *saved == git_digest(current.as_str());
        }
        // Old pins have only a raw clone digest. The provider required the
        // same origin and repository path, but allowed ASCII case changes.
        let mut repo = ResolvedRepo::new(
            &pin.repo,
            pin.provider,
            &pin.owner,
            &pin.web_base,
            &pin.api_base,
            "",
        );
        let Some(bound) = Self::push_url(&repo) else {
            return false;
        };
        if pin.git_digest == git_digest("") {
            return &bound == current;
        }
        if bound.origin() != current.origin() || !bound.path().eq_ignore_ascii_case(current.path())
        {
            return false;
        }
        // Either the web prefix or the API fallback may prove the exact path
        // spelling. A digest miss alone proves nothing about the path, since
        // the clone hostname could have been spelled differently.
        let web = forge::github::git::resolved_git_url(&repo);
        repo.web_base.clear();
        let api = forge::github::git::resolved_git_url(&repo);
        for candidate in [web, api].into_iter().flatten() {
            let route = candidate.strip_suffix(".git").unwrap_or(&candidate);
            if ["", ".git", "/", ".git/"]
                .iter()
                .any(|suffix| git_digest(&format!("{route}{suffix}")) == pin.git_digest)
            {
                return Url::parse(route).is_ok_and(|saved| &saved == current);
            }
        }
        true
    }

    fn same_api(a: &str, b: &str) -> bool {
        // URL origins include the effective port. Enterprise installations
        // can also occupy separate paths on the same host.
        match (Url::parse(a), Url::parse(b)) {
            (Ok(a), Ok(b)) => a.origin() == b.origin() && a.path() == b.path(),
            _ => a == b,
        }
    }

    fn excludes(&self, target: &TargetIdentity, push: Option<&Url>, plan: &Plan<'_>) -> bool {
        if self.tag != plan.tag && (self.name != plan.release || self.version != plan.next) {
            return false;
        }
        // A profile rename changes neither the API repository nor the Git ref.
        // A legacy record without a public pin is scoped to this journal.
        self.public_target.as_ref().is_none_or(|prior| {
            (!prior.git_digest.is_empty()
                && prior.git_digest == target.git_digest
                && prior.git_digest != git_digest(""))
                || push.is_some_and(|current| self.same_push(prior, current))
                || (prior.provider == target.provider
                    && Self::same_api(&prior.api_base, &target.api_base)
                    && prior.owner.eq_ignore_ascii_case(&target.owner)
                    && prior.repo.eq_ignore_ascii_case(&target.repo))
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Record {
    pub name: String,
    pub base: String,
    pub current: String,
    pub next: String,
    pub tag: String,
    #[serde(default)]
    target: Option<TargetIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public_target: Option<TargetIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    push_destination: Option<String>,
    pub(super) revision: u64,
    created: String,
    pub(super) merge_targets: Vec<String>,
    head: Option<String>,
    pr: Option<u64>,
    landed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    builds: Option<Requests>,
    tag_intent: bool,
    tagged: bool,
    status_after: Option<u64>,
    report: Option<Report>,
    done: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    supersessions: Vec<Supersession>,
    /// FORGE-17's fields (M's tree, R, the publication intent, supersession), kept as written.
    #[serde(flatten, default)]
    pub(super) extra: serde_json::Map<String, Value>,
}
impl Record {
    pub(super) fn check_staged_head(&self, rebuilt: &str) -> Result<()> {
        if self.head.as_deref().is_some_and(|head| head != rebuilt) {
            return Err(invalid("rebuilt bump differs from the recorded head"));
        }
        Ok(())
    }

    fn branch(&self) -> String {
        format!("release-bump/{}/{}/{}", self.name, self.next, self.base)
    }

    fn superseded(&self) -> bool {
        self.extra.get("superseded") == Some(&Value::Bool(true))
    }

    fn target_matches(&self, target: &ResolvedRepo, s: &Settings) -> bool {
        match &self.target {
            Some(recorded) => {
                let expected = TargetIdentity::of(target);
                recorded.provider == expected.provider
                    && (recorded.git_digest == expected.git_digest
                        || (self.public_target.is_none() && recorded.git_digest.is_empty()))
                    && recorded.profile_id == expected.profile_id
                    && recorded.api_base.eq_ignore_ascii_case(&expected.api_base)
                    && recorded.web_base.eq_ignore_ascii_case(&expected.web_base)
                    && recorded.owner.eq_ignore_ascii_case(&expected.owner)
                    && recorded.repo.eq_ignore_ascii_case(&expected.repo)
            }
            // Legacy records predating named profiles belong strictly to the legacy default GitHub profile.
            None => {
                target.legacy_github
                    && forge::github::release_host(target).is_ok()
                    && target.is_default_github_api()
                    && target.owner.eq_ignore_ascii_case(&s.owner)
            }
        }
    }
}

impl crate::release_back::version::TapJournal for (&mut Journal<'_>, &mut Record) {
    fn save_tap(
        &mut self,
        key: String,
        value: Value,
    ) -> crate::release_back::port::BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.1.extra.insert(key, value);
            self.0.save(self.1).await
        })
    }
}

/// A repository released back from the fork (FORGE-17): its tag goes on the release commit.
pub fn released_back(s: &Settings, repo: &str) -> bool {
    s.release_config
        .as_ref()
        .is_some_and(|c| c.repos.contains_key(&hgl_ai_proto::repo_key(repo)))
}

/// Resolve the public side independently from the working writer.
pub fn publication_target(s: &Settings, repo: &str) -> Result<ResolvedRepo> {
    if released_back(s, repo) {
        let providers = forge::release_back::providers_from_settings(s, None, None);
        let public = providers.public.version_target(repo)?;
        // An override never inherits the profile's writer credential. A bump
        // can only stage on the same fork used by release-back.
        let working = s.resolved_repo(repo);
        let mapping = &s.release_config.as_ref().unwrap().repos[&hgl_ai_proto::repo_key(repo)];
        if (s.forge.is_some()
            && providers.fork.version_target(repo)?.clone_url != working.clone_url)
            || mapping
                .fork_url
                .as_ref()
                .is_some_and(|url| url != &working.clone_url)
        {
            return Err(invalid(
                "release fork_url differs from the working writer destination",
            ));
        }
        forge::github::git::resolved_git_url(&public)?;
        Ok(public)
    } else {
        Ok(s.resolved_repo(repo))
    }
}

/// Keep the journal's exclusions even when its latest intent cannot be replayed.
pub(super) struct Checkpoint {
    saved: Option<Record>,
    supersessions: Vec<Supersession>,
    working: TargetIdentity,
    public: Option<TargetIdentity>,
    push_url: Option<Url>,
}

impl Checkpoint {
    pub(super) fn read(
        bytes: Option<&[u8]>,
        s: &Settings,
        working: &ResolvedRepo,
        public: Option<&ResolvedRepo>,
    ) -> Result<Self> {
        let mut checkpoint = Self {
            saved: None,
            supersessions: Vec::new(),
            working: TargetIdentity::of(working),
            public: public.map(TargetIdentity::of),
            push_url: Supersession::push_url(public.unwrap_or(working)),
        };
        let Some(bytes) = bytes else {
            return Ok(checkpoint);
        };
        if public.is_some() {
            serde_json::from_slice::<crate::release_back::version::VersionRecord>(bytes)
                .map_err(|_| invalid("invalid version record on hub"))?
                .validate()?;
        }
        let record: Record = serde_json::from_slice(bytes)
            .map_err(|_| invalid("invalid release progress on hub"))?;
        checkpoint.supersessions = record.supersessions.clone();
        // Fold the last supersession into the next intent in the same revision
        // check. This also covers records written before the landing check.
        if record.superseded() {
            checkpoint.supersessions.push(Supersession {
                public_target: record.public_target.clone(),
                push_destination: record.push_destination.clone(),
                name: record.name.clone(),
                version: record.next.clone(),
                tag: record.tag.clone(),
            });
        }
        if record.target_matches(working, s)
            && (record.public_target.is_none() || record.public_target == checkpoint.public)
        {
            checkpoint.saved = Some(record);
        } else if !record.done {
            return Err(invalid(
                "an unfinished release belongs to a different forge profile or repository",
            ));
        }
        Ok(checkpoint)
    }

    pub(super) async fn intent_at_main(
        &mut self,
        latest: &str,
        opts: &Execution<'_>,
        forge: &impl Forge,
        active: impl AsyncFnOnce() -> Result<Option<BuildEntry>>,
        release_file: impl Future<Output = Result<String>>,
        save: impl AsyncFnOnce(&Record) -> Result<()>,
    ) -> Result<&mut Option<Record>> {
        if let Some(r) = &mut self.saved
            && !r.done
        {
            let repo = opts.repo;
            let name = opts.name.unwrap_or(repo);
            let unlanded = r.pr.is_none()
                && r.landed.is_none()
                && !r.tag_intent
                && !r.tagged
                && r.report.is_none();
            let stale = unlanded && r.base != latest;
            let removed =
                stale && self.public.is_some() && opts.config.select(repo, Some(&r.name)).is_err();
            // Restoring the exact file can give it a new import revision.
            // Preserve any staged head for prepare's exact rebuild check.
            if unlanded
                && self.public.is_some()
                && r.base == latest
                && r.name == name
                && r.revision != opts.revision
            {
                if let Some(head) = &r.head {
                    hgl_ai_proto::check_head(head)?;
                }
                verify_import(opts.revision, active().await?, release_file).await?;
                r.revision = opts.revision;
                save(r).await?;
            } else if removed && let Some(head) = &r.head {
                // A saved head can precede branch publication or a lost PR reply.
                // Retire durably before selection of the removed name can fail.
                hgl_ai_proto::check_head(head)?;
                hgl_ai_proto::check_head(&r.base)?;
                let pulls = forge
                    .branch_pulls(repo, &r.branch(), BranchPulls::Any)
                    .await
                    .map_err(crate::redacted_gh_error(
                        "could not verify unfinished release PRs",
                    ))?;
                if pulls.is_empty() {
                    r.done = true;
                    r.extra.insert(
                        crate::release_back::version::RETIRED_BEFORE_PR.into(),
                        Value::Bool(true),
                    );
                    save(r).await?;
                }
            }
            if stale && r.head.is_none() && (r.name == name || removed) {
                self.saved = None;
            } else if !r.done && r.name != name {
                return Err(invalid(
                    "an unfinished release requires its original named configuration and revision",
                ));
            }
        }
        Ok(&mut self.saved)
    }

    pub(super) fn start(self, plan: Plan<'_>, created: String) -> Result<Record> {
        if self.saved.as_ref().is_some_and(|r| !r.done) {
            return Err(invalid("cannot replace an unfinished release"));
        }
        let target = self.public.as_ref().unwrap_or(&self.working);
        if self
            .supersessions
            .iter()
            .any(|prior| prior.excludes(target, self.push_url.as_ref(), &plan))
        {
            return Err(invalid(format!(
                "version or tag for {} was superseded",
                plan.next
            )));
        }
        Ok(Record {
            name: plan.release.into(),
            base: plan.main,
            current: plan.current,
            next: plan.next,
            tag: plan.tag,
            target: Some(self.working),
            public_target: self.public,
            push_destination: self.push_url.map(|url| git_digest(url.as_str())),
            revision: plan.config_revision,
            created,
            merge_targets: plan.merge_targets.into_iter().map(str::to_owned).collect(),
            head: None,
            pr: None,
            landed: None,
            builds: None,
            tag_intent: false,
            tagged: false,
            status_after: None,
            report: None,
            done: false,
            supersessions: self.supersessions,
            extra: serde_json::Map::new(),
        })
    }
}

async fn verify_import(
    revision: u64,
    active: Option<BuildEntry>,
    release_file: impl Future<Output = Result<String>>,
) -> Result<()> {
    let active = active.ok_or_else(|| invalid("release configuration missing"))?;
    if active.revision != revision || active.value != release_file.await?.as_bytes() {
        return Err(invalid(
            "active release configuration differs from release.toml at current main",
        ));
    }
    Ok(())
}

struct Journal<'a> {
    bus: &'a Bus,
    key: String,
    rev: u64,
}
impl Journal<'_> {
    /// Only called after bump_pull verified the recorded PR identity and closure.
    async fn retire_closed(&mut self, record: &mut Record) -> Result<()> {
        if record.landed.is_some() {
            return Err(invalid("recorded bump landing changed"));
        }
        record.done = true;
        record.extra.insert("cancelled".into(), Value::Bool(true));
        self.save(record).await
    }

    async fn save(&mut self, record: &Record) -> Result<()> {
        self.write(record, None).await
    }

    async fn write(
        &mut self,
        record: &Record,
        fence: Option<&hgl_ai_bus::LandingBuildFence>,
    ) -> Result<()> {
        let bytes =
            serde_json::to_vec(record).map_err(|_| invalid("cannot encode release progress"))?;
        self.rev = match fence {
            Some(fence) => fence.update(self.bus, &self.key, &bytes, self.rev).await?,
            None => self.bus.build_update(&self.key, &bytes, self.rev).await?,
        };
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

pub(super) async fn owner<G: Gh>(gh: &G, target: &BumpRepo, expected: &str) -> Result<()> {
    let user: Value = get(gh, &target.user_endpoint(), 16 << 10).await?;
    if !user["login"]
        .as_str()
        .is_some_and(|u| !expected.is_empty() && u.eq_ignore_ascii_case(expected))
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
    app: &G,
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
) -> Result<Outcome> {
    let repo = opts.repo;
    super::check_repo(repo)?;
    if !s.repos.iter().any(|r| r.eq_ignore_ascii_case(repo)) {
        return Err(invalid(
            "release repository is not configured in this fleet",
        ));
    }
    let target = BumpRepo::from_resolved(publication_target(s, repo)?)?;
    check_bound_token(gh, target.host(), "owner")?;
    check_bound_token(app, target.host(), "publication")?;
    if fleet.git_read_token().is_some() {
        let working = s.resolved_repo(repo);
        check_bound_token(fleet, forge::github::release_host(&working)?, "fleet")?;
    }
    Guard::new(Some(bus), None)
        .check("authenticating release owner")
        .await?;
    let expected = if released_back(s, repo) {
        &s.owner
    } else {
        target.owner()
    };
    owner(gh, &target, expected).await?;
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
    let app = crate::guard::Checked::new(app, guard);
    let result = async {
        let fork = released_back(s, repo);
        let forge = forge::for_repo(&fleet, s, repo)?.with_hub(Some(bus));
        let login = forge.writer_login().await
            .map_err(crate::redacted_gh_error("could not verify bump author"))?;
        if !allowed_bump_author(&login, repo, s) {
            return Err(invalid(
                "the working credential must authenticate a non-owner fleet login listed in github.note_authors",
            ));
        }
        let public = if fork {
            Some(forge::for_resolved(Some(&app), target.resolved.clone(), Default::default())?)
        } else { None };
        let author = Author { forge: &forge, login, public };
        Box::pin(run(&checked, &author, &target, s, bus, guard, opts, hooks)).await
    }.await;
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
) -> Result<Outcome> {
    let repo = opts.repo;
    let name = opts.name.unwrap_or(repo);
    let forge = author.forge;
    let working = s.resolved_repo(repo);
    let full = working.full_name();
    let api = target.api();
    let fork = released_back(s, repo);
    guard.check("starting the release").await?;
    let key = format!("bump.{repo}");
    let entry = bus.build_get(&key).await?;
    let mut journal = Journal {
        bus,
        key,
        rev: entry.as_ref().map_or(0, |entry| entry.revision),
    };
    let mut checkpoint = Checkpoint::read(
        entry.as_ref().map(|entry| entry.value.as_slice()),
        s,
        &working,
        fork.then_some(&target.resolved),
    )?;
    if !super::config::component(name) {
        return Err(invalid("release name cannot form a safe version branch"));
    }
    // Publication is already verified. Replaying the status needs only
    // the authenticated report and cursor, even if its import was replaced.
    if let Some(r) = checkpoint.saved.take_if(|r| !r.done && r.report.is_some()) {
        if r.name != name {
            return Err(invalid("an unfinished release requires its original name"));
        }
        if opts.merge.is_some() || opts.merge_tap {
            return Err(invalid(
                "release status replay cannot merge taps. Rerun gh bump without --merge or --merge-tap",
            ));
        }
        return finish_status(&mut journal, r, s, guard).await;
    }
    let latest = forge
        .landing_main_head(repo)
        .await
        .map_err(crate::redacted_gh_error("could not read main"))?;
    let active = async || Ok(bus.build_get(&release::config_key(repo)).await?);
    let release_file = async |base: &str| forge.version_file(repo, base, "release.toml").await;
    let saved = checkpoint
        .intent_at_main(
            &latest,
            &opts,
            forge,
            &active,
            release_file(&latest),
            async |record| {
                guard.check("updating the unlanded bump intent").await?;
                journal.save(record).await
            },
        )
        .await?;
    if let Some(r) = saved.as_ref()
        && r.done
        && r.name == name
        && let Some(report) = &r.report
        && report.commit == latest
    {
        return Ok(Outcome::Released(report.clone()));
    }
    let mut recovering_merge = false;
    // A closed unmerged PR stays closed. Once its base is stale a fresh plan
    // uses a different branch. A merged PR always resumes publication.
    if let Some(r) = saved.as_ref()
        && !r.done
        && (r.base != latest || (fork && r.pr.is_some()))
        && r.landed.is_none()
        && (r.pr.is_some() || r.head.is_some())
    {
        let prior = match r.pr {
            Some(n) => Some(n),
            None => prior_pr(forge, repo, &r.branch()).await?,
        };
        let stale = if let Some(n) = prior {
            let pr = bump_pull(forge, repo, n, r, &full, &author.login).await?;
            recovering_merge = fork && pr.merged;
            if pr.state == "closed" && !pr.merged {
                if fork {
                    let record = saved.as_mut().unwrap();
                    record.pr = Some(n);
                    journal.retire_closed(record).await?;
                    if record.base == latest {
                        return Err(invalid(
                            "bump PR closed without merging; reservation released",
                        ));
                    }
                }
                true
            } else {
                if r.pr.is_none() {
                    let record = saved.as_mut().unwrap();
                    record.pr = Some(n);
                    journal.save(record).await?;
                }
                false
            }
        } else {
            true
        };
        if stale {
            *saved = None;
        }
    }
    // A reopened PR on the same base still owns its deterministic branch.
    // Restore the verified head before delegating, even if a prior run marked
    // the closed intent done. Never regenerate the timestamp on that branch.
    let cancelled = fork
        && saved.as_ref().is_some_and(|r| {
            r.done
                && r.landed.is_none()
                && r.name == name
                && r.base == latest
                && r.extra.get("cancelled") == Some(&Value::Bool(true))
        });
    if cancelled
        && let Some(r) = saved.as_mut()
        && let Some(n) = r.pr
    {
        let pr = bump_pull(forge, repo, n, r, &full, &author.login).await?;
        if pr.state == "open" && !pr.merged {
            r.done = false;
            r.extra.remove("cancelled");
        }
    }
    // Only an authenticated journal can override the active import. A lost
    // push reply leaves tag_intent set even before tagged is checkpointed.
    let pinned;
    let config = if let Some(r) = saved.as_ref()
        && !r.done
    {
        if r.revision != opts.revision
            && !(r.tag_intent || recovering_merge || (fork && r.landed.is_some()))
        {
            return Err(invalid(
                "an unfinished release requires its original named configuration and revision",
            ));
        }
        if r.revision != opts.revision {
            let text = release_file(&r.base).await?;
            pinned = release::Config::parse(repo, &text)?;
            &pinned
        } else {
            opts.config
        }
    } else {
        opts.config
    };
    let release::Entry::Sources(release) = config.select(repo, Some(name))? else {
        return Err(invalid("execution requires explicit version sources"));
    };
    if !matches!(release.trigger.kind, TriggerKind::Tag) || release.trigger.workflows.is_empty() {
        return Err(invalid(
            "execution supports tag triggers with monitored workflows, GitHub assets and workflow-created tap pull requests",
        ));
    }
    let merge = if opts.merge_tap {
        Some(release.single_tap_name()?)
    } else {
        opts.merge
    };
    if fork
        && let Some(r) = saved.as_ref()
        && r.name == name
        && let Some(merged) = &r.landed
        && (!r.done || (merged == &latest && !r.superseded()))
    {
        if let Some(merge) = merge
            && !r.merge_targets.iter().any(|m| m == merge)
        {
            return Err(invalid(
                "tap merge choice differs from the recorded release",
            ));
        }
        return Ok(Outcome::Landed {
            commit: merged.clone(),
            tag: r.tag.clone(),
        });
    }
    let (mut r, resumed) = if let Some(r) = saved.take_if(|r| !r.done) {
        if let Some(merge) = merge
            && !r.merge_targets.iter().any(|m| m == merge)
        {
            return Err(invalid(
                "tap merge choice differs from the recorded release",
            ));
        }
        if cancelled {
            guard.check("restoring reopened release intent").await?;
            journal.save(&r).await?;
        }
        (r, true)
    } else {
        let req = PlanOpts {
            repo,
            release,
            revision: opts.revision,
            today: opts.today,
            part: opts.part,
            merge,
        };
        let plan = plan_snapshot(forge, author.public.as_ref(), req).await?;
        if cancelled
            && saved
                .as_ref()
                .is_some_and(|r| r.base == plan.main && r.next == plan.next)
        {
            return Err(invalid(
                "bump PR closed without merging; reopen it to resume this version",
            ));
        }
        let r = checkpoint.start(
            plan,
            Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        )?;
        verify_import(r.revision, active().await?, release_file(&r.base)).await?;
        if fork {
            forge.check_release_blockers(repo).await?;
        }
        publish::validate_targets(gh, target, s, release, &r, &r.base, Some(forge)).await?;
        if !fork {
            publish::preflight(gh, &api, release, &r.base).await?;
        }
        guard.check("saving release intent").await?;
        journal.save(&r).await?;
        (r, false)
    };
    if resumed {
        publish::validate_targets(
            gh,
            target,
            s,
            release,
            &r,
            r.landed.as_deref().unwrap_or(&r.base),
            Some(forge),
        )
        .await?;
    }
    let pr = prepare(author, &full, guard, &mut journal, &mut r, repo, release).await?;
    let operation = Operation {
        gh,
        author: &author.login,
        public: author.public.as_ref(),
        forge,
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
    if fork {
        return Ok(Outcome::Landed {
            commit: merged,
            tag: r.tag,
        });
    }
    operation
        .publish(&mut journal, &mut r, pr, merged, hooks.locks)
        .await?;
    finish_status(&mut journal, r, s, guard).await
}

async fn finish_status(
    journal: &mut Journal<'_>,
    mut r: Record,
    s: &Settings,
    guard: Guard<'_>,
) -> Result<Outcome> {
    let report = r
        .report
        .as_ref()
        .ok_or_else(|| invalid("missing release report"))?;
    guard.check("publishing release status").await?;
    status_once(
        journal.bus,
        s,
        &report.to_string(),
        r.status_after
            .ok_or_else(|| invalid("missing release status checkpoint"))?,
    )
    .await?;
    let report = report.clone();
    r.done = true;
    journal.save(&r).await?;
    Ok(Outcome::Released(report))
}

struct Operation<'a, G> {
    forge: &'a Adapter<'a, G>,
    gh: &'a G,
    author: &'a str,
    public: Option<&'a Adapter<'a, G>>,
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
            forge,
            bus,
            guard,
            repo,
            full,
            ..
        } = *self;
        let deadline = self.deadline()?;
        let head = r
            .head
            .as_deref()
            .ok_or_else(|| invalid("missing planned bump commit"))?;
        loop {
            let pull = bump_pull(forge, repo, pr, r, full, self.author).await?;
            if pull.merged {
                let merged = pull
                    .merge_commit
                    .ok_or_else(|| invalid("missing bump merge commit"))?;
                let tree = landing_tree(forge, repo, &r.base, head, &merged).await?;
                if r.landed.as_deref() != Some(&merged) {
                    if r.landed.is_some() {
                        return Err(invalid("recorded bump landing changed"));
                    }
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
                    r.extra.insert("tree".into(), Value::String(tree));
                    journal.save(r).await?;
                }
                return Ok(merged);
            }
            if pull.state != "open" {
                if pull.state == "closed" && released_back(self.s, repo) {
                    journal.retire_closed(r).await?;
                }
                return Err(invalid("bump PR closed without merging; tag refused"));
            }
            fresh(forge, r, bus, repo).await?;
            if !released_back(self.s, repo) {
                guard.check("requesting bump review").await?;
                request_review(guard, pr, head)
                    .await
                    .map_err(crate::redacted_gh_error(
                        "could not request the exact-head bot review",
                    ))?;
            }
            let pull = bump_pull(forge, repo, pr, r, full, self.author).await?;
            if pull.merged {
                continue;
            }
            if pull.state != "open" {
                if pull.state == "closed" && released_back(self.s, repo) {
                    journal.retire_closed(r).await?;
                }
                return Err(invalid("bump PR closed without merging; tag refused"));
            }
            fresh(forge, r, bus, repo).await?;
            if pull.review_tier.is_none() {
                guard.check("applying bump review tier").await?;
                forge
                    .add_label(repo, pr, "tier-1")
                    .await
                    .map_err(crate::redacted_gh_error("applying bump review tier"))?;
            }
            if let Some(public) = self.public {
                forge.check_release_blockers(repo).await?;
                if public.version_tags(repo).await?.contains(&r.tag) {
                    return Err(invalid(
                        "public release tag already exists; bump landing refused",
                    ));
                }
                fresh(forge, r, bus, repo).await?;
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
    ) -> Result<()> {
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
        let deadline = self.deadline()?;
        let tag_lock = locks
            .acquire_landing(
                bus,
                s,
                &hgl_ai_proto::repo_key(repo),
                "release tag and workflows",
                Duration::ZERO,
            )
            .await?;
        let release_guard = Guard::new(Some(bus), Some(&tag_lock));
        // The inner client already checks the bump lease and hub hold. Check
        // the landing lease too, including on each workflow and asset page.
        let gh = &crate::guard::Checked::new(gh, Guard::new(None, Some(&tag_lock)));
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
                        let text = super::file_contents(gh, api, &tip, source.path()).await?;
                        if source.read(&text)? != r.next {
                            return Err(invalid(
                                "main contains a different release version; tag refused",
                            ));
                        }
                    }
                }
                check_config(bus, repo, r.revision).await?;
                publish::validate_targets(gh, target, s, release, r, &merged, None).await?;
                publish::preflight(gh, api, release, &merged).await?;
                owner(gh, target, target.owner()).await?;
                guard.check("requesting release builds").await?;
                let key = hgl_ai_proto::repo_key(repo);
                if r.builds.is_none() {
                    r.builds = Some(bus.plan(&key, &merged).await?);
                    journal.save(r).await?;
                }
                let builds = r.builds.as_ref().expect("stored above");
                match bus.check(builds, &key, &merged).await? {
                    Verdict::Passed => {}
                    Verdict::Pending(why) => {
                        return Err(Error::LandingStopped(format!(
                            "{why}. Rerun gh bump to resume"
                        )));
                    }
                    Verdict::Failed(why) => {
                        // A new invocation may retry both platforms together.
                        r.builds = None;
                        journal.save(r).await?;
                        return Err(invalid(why));
                    }
                }
                if target.main_head(gh).await? != tip {
                    return Err(invalid("main advanced during tag preflight; tag refused"));
                }
                r.tag_intent = true;
                journal.save(r).await?;
                guard.check("pushing owner-authorised release tag").await?;
                release_guard
                    .check("pushing owner-authorised release tag")
                    .await?;
                check_config(bus, repo, r.revision).await?;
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
                &r.clone(),
                &mut (&mut *journal, &mut *r),
                &merged,
                deadline,
                self.interval,
            )
            .await?;
            confirm_tag(gh, &refpath, &merged).await?;
            r.report = Some(Report {
                repo: repo.into(),
                release: r.name.clone(),
                version: r.next.clone(),
                tag: r.tag.clone(),
                commit: merged,
                pr,
                assets,
                taps,
            });
            // Commit the verdict and the replay cursor together before a
            // successor can acquire the landing lease and advance main.
            r.status_after = Some(
                bus.owner_event_last(&hgl_ai_owner::event::status_subject())
                    .await?
                    .map_or(0, |m| m.seq),
            );
            guard.confirm_lock("recording the release report").await?;
            release_guard
                .confirm_lock("recording the release report")
                .await?;
            journal.write(r, Some(tag_lock.build_fence()?)).await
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
async fn fresh(forge: &impl Forge, r: &Record, bus: &Bus, repo: &str) -> Result<()> {
    check_config(bus, repo, r.revision).await?;
    if forge.landing_main_head(repo).await? != r.base {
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

async fn prior_pr(forge: &impl Forge, repo: &str, branch: &str) -> Result<Option<u64>> {
    let pulls = forge
        .branch_pulls(repo, branch, BranchPulls::Any)
        .await
        .map_err(crate::redacted_gh_error("could not find existing bump PR"))?;
    let pulls: Vec<_> = pulls
        .into_iter()
        .filter(|p| p.base.as_deref() == Some("main"))
        .collect();
    match pulls.as_slice() {
        [] => Ok(None),
        [one] if one.number > 0 => Ok(Some(one.number)),
        _ => Err(invalid("ambiguous bump pull request")),
    }
}

async fn bump_pull(
    forge: &impl Forge,
    repo: &str,
    number: u64,
    r: &Record,
    full: &str,
    author: &str,
) -> Result<PullRequest> {
    let found = forge
        .pull_identity(repo, number)
        .await
        .map_err(crate::redacted_gh_error("could not read bump PR"))?;
    let pr = found.pr;
    if !found.author.is_some_and(|a| a.eq_ignore_ascii_case(author))
        || pr.number != number
        || pr.branch != r.branch()
        || Some(&pr.head) != r.head.as_ref()
        || pr.base != "main"
        || !pr.head_is_on(full)
        || !found
            .base_repo
            .is_some_and(|b| b.eq_ignore_ascii_case(full))
    {
        return Err(invalid(
            "PR author, repository, branch or exact head differs from the release intent",
        ));
    }
    Ok(pr)
}

async fn landing_tree(
    forge: &impl Forge,
    repo: &str,
    base: &str,
    head: &str,
    merged: &str,
) -> Result<String> {
    let read = async |sha: &str| {
        hgl_ai_proto::check_head(sha)?;
        forge
            .commit_meta(repo, sha)
            .await
            .map_err(crate::redacted_gh_error("could not verify bump commit"))?
            .filter(|c| c.sha == sha)
            .ok_or_else(|| invalid("missing or mismatched bump commit"))
    };
    let commit = read(merged).await?;
    let bump = read(head).await?;
    let tree = bump.tree.ok_or_else(|| invalid("missing bump tree"))?;
    hgl_ai_proto::check_head(&tree)?;
    if commit.parents.first().map(String::as_str) != Some(base)
        || commit.tree.as_ref() != Some(&tree)
    {
        return Err(invalid(
            "landed commit differs from the approved version-only tree or base; tag refused",
        ));
    }
    Ok(tree)
}

async fn prepare<G: Gh>(
    author: &Author<'_, G>,
    full: &str,
    guard: Guard<'_>,
    journal: &mut Journal<'_>,
    r: &mut Record,
    repo: &str,
    release: &Release,
) -> Result<u64> {
    if let Some(pr) = r.pr {
        return Ok(pr);
    }
    let forge = author.forge;
    let fence = Fence::new(guard);
    fresh(forge, r, journal.bus, repo).await?;
    let staged = forge
        .stage_version(
            repo,
            &VersionChange {
                release,
                base: &r.base,
                current: &r.current,
                next: &r.next,
                author: &author.login,
                created: &r.created,
            },
            &fence,
        )
        .await
        .map_err(crate::redacted_gh_error(
            "could not stage version-only commit",
        ))?;
    r.check_staged_head(staged.head())?;
    if r.head.is_none() {
        r.head = Some(staged.head().to_owned());
        journal.save(r).await?;
    }
    let branch = r.branch();
    fresh(forge, r, journal.bus, repo).await?;
    forge
        .publish_version_branch(repo, &branch, &staged, &fence)
        .await
        .map_err(crate::redacted_gh_error(
            "creating bump branch; rerun to reconcile",
        ))?;
    let number = match prior_pr(forge, repo, &branch).await? {
        None => {
            fresh(forge, r, journal.bus, repo).await?;
            guard.check("opening bump PR").await?;
            let opened = forge
                .open_pull_request(
                    repo,
                    &NewPullRequest {
                        title: format!("Release {}", r.next),
                        body: "Version-only release bump.".into(),
                        branch,
                        base: "main".into(),
                        draft: false,
                    },
                )
                .await
                .map_err(crate::redacted_gh_error(
                    "opening bump PR; rerun to reconcile",
                ))?;
            if opened.head != staged.head() {
                return Err(invalid("bump branch moved while opening the PR"));
            }
            opened.number
        }
        Some(number) => number,
    };
    bump_pull(forge, repo, number, r, full, &author.login).await?;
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
