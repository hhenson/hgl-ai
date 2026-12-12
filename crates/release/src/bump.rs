//! Plan a bump from an imported release configuration using read-only forge calls.

mod config;
mod execute;
mod files;
#[cfg(any(test, feature = "test-util"))]
mod git;
mod preflight;
#[cfg(any(test, feature = "test-util"))]
#[allow(unused_imports)]
pub use git::{push_owner_tag, resolved_git_url};
mod publish;
mod version_port;
pub use execute::{Execution, Hooks, LandingProgress, Report, execute};
pub use execute::{Outcome, allowed_bump_author, publication_target, released_back};
#[cfg(test)]
pub(crate) use files::version_only;
pub use version_port::GhVersionPort;
mod version;

use std::fmt::{self, Write as _};

use crate::forge::{self, Adapter, Forge};
use chrono::NaiveDate;
use hgl_ai_proto::repo_key;
use serde::{Deserialize, Serialize};

use crate::exec::{self, Gh, ReadOnly};
use crate::forge::{ForgeProvider, ResolvedRepo};
use crate::{Result, Settings, invalid, redacted_gh_error};

/// Durable profile/endpoint/repository identity stored in bump progress records so a profile
/// switch cannot return or resume another profile's release state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TargetIdentity {
    pub(crate) provider: ForgeProvider,
    #[serde(default)]
    pub(crate) profile_id: String,
    pub(crate) api_base: String,
    #[serde(default)]
    pub(crate) web_base: String,
    pub(crate) owner: String,
    pub(crate) repo: String,
    #[serde(default)]
    git_digest: String,
}

impl TargetIdentity {
    fn of(resolved: &ResolvedRepo) -> Self {
        TargetIdentity {
            provider: resolved.provider,
            profile_id: resolved.profile_id.clone(),
            api_base: resolved.api_base.trim_end_matches('/').to_owned(),
            web_base: resolved.web_base.trim_end_matches('/').to_owned(),
            owner: resolved.owner.clone(),
            repo: resolved.repo.clone(),
            git_digest: crate::release_back::store::git_digest(&resolved.clone_url),
        }
    }
}

/// Public repository for owner authentication and tag publication.
pub(crate) struct BumpRepo {
    pub(crate) resolved: ResolvedRepo,
    host: String,
}

impl BumpRepo {
    pub(crate) fn resolve(s: &Settings, repo: &str) -> Result<Self> {
        s.ensure_not_tap(repo)?;
        Self::from_resolved(s.resolved_repo(repo))
    }

    /// A GitHub target already resolved, such as the public side of a released-back repository.
    pub(crate) fn from_resolved(resolved: ResolvedRepo) -> Result<Self> {
        check_repo(&resolved.owner)?;
        check_repo(&resolved.repo)?;
        let host = forge::github::release_host(&resolved)?.to_owned();
        if !resolved.web_base.is_empty() && exec::origin_of(&resolved.web_base).is_none() {
            return Err(invalid("invalid resolved forge web_base"));
        }
        Ok(Self { resolved, host })
    }

    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    pub(crate) fn owner(&self) -> &str {
        &self.resolved.owner
    }

    pub(crate) fn web_base(&self) -> &str {
        self.resolved.web_base.trim_end_matches('/')
    }

    pub(crate) fn full(&self) -> String {
        format!("{}/{}", self.resolved.owner, self.resolved.repo)
    }

    pub(crate) fn endpoint(&self, relative: &str) -> String {
        if self.resolved.is_default_github_api() {
            relative.to_owned()
        } else {
            format!(
                "{}/{}",
                self.resolved.api_base.trim_end_matches('/'),
                relative.trim_start_matches('/')
            )
        }
    }

    pub(crate) fn user_endpoint(&self) -> String {
        self.endpoint("user")
    }

    pub(crate) fn api(&self) -> String {
        self.endpoint(&format!("repos/{}", self.full()))
    }

    pub(crate) fn pull_url(&self, number: u64) -> String {
        format!("{}/{}/pull/{number}", self.web_base(), self.full())
    }

    pub(crate) async fn main_head<G: Gh>(&self, gh: &G) -> Result<String> {
        let path = self.endpoint(&format!("repos/{}/git/ref/heads/main", self.full()));
        crate::forge::github::main_head_at(gh, &path).await
    }
}

pub(crate) use config::check_repo;
pub use config::{Release, TriggerKind};
pub use publish::release_variables_at_main;
pub use version::Part;

use config::{Scheme, Source, Target, Trigger, component};

pub(crate) fn valid_tag(tag: &str) -> bool {
    component(tag) && !tag.ends_with(".lock")
}

pub fn parse_selector(selector: &str) -> Result<(String, Option<String>)> {
    let (repo, name) = match selector.split_once(':') {
        Some((repo, name)) if check_repo(name).is_ok() => (repo, Some(name.to_string())),
        Some(_) => return Err(invalid("expected a release selector REPO[:NAME]")),
        None => (selector, None),
    };
    check_repo(repo)?;
    Ok((repo_key(repo), name))
}

/// The admin-written bump journal binds the tool's PR to the head and base it prepared.
/// A branch name, tier label or request from the landing client cannot supply that proof.
pub async fn recorded_landing(
    bus: &hgl_ai_bus::Bus,
    repo: &str,
    pr: u64,
    head: &str,
    branch: &str,
    main: &str,
) -> Result<bool> {
    #[derive(Deserialize)]
    struct Intent {
        name: String,
        next: String,
        base: String,
        head: Option<String>,
        pr: Option<u64>,
        done: bool,
    }

    let entry = bus.build_get(&format!("bump.{}", repo_key(repo))).await?;
    let intent = entry.and_then(|e| serde_json::from_slice::<Intent>(&e.value).ok());
    Ok(intent.is_some_and(|i| {
        !i.done
            && i.pr == Some(pr)
            && i.head.as_deref() == Some(head)
            && i.base == main
            && branch == format!("release-bump/{}/{}/{}", i.name, i.next, i.base)
    }))
}

#[derive(Debug, Serialize)]
pub struct Plan<'a> {
    pub repo: &'a str,
    pub release: &'a str,
    pub config_revision: u64,
    pub main: String,
    pub current: String,
    pub next: String,
    pub scheme: Scheme,
    pub tag: String,
    pub files: Vec<&'a str>,
    pub trigger: &'a Trigger,
    pub targets: &'a [Target],
    pub merge_targets: Vec<&'a str>,
}

impl fmt::Display for Plan<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Dry run for {}:{}", self.repo, self.release)?;
        writeln!(
            f,
            "Main {} (release config revision {})",
            self.main, self.config_revision
        )?;
        writeln!(
            f,
            "Version {} -> {} (tag {})",
            self.current, self.next, self.tag
        )?;
        writeln!(f, "Version files: {}", self.files.join(", "))?;
        let trigger = match self.trigger.kind {
            TriggerKind::Tag => "tag",
            TriggerKind::WorkflowDispatch => "workflow-dispatch",
            TriggerKind::None => "none",
        };
        write!(f, "Trigger: {trigger}")?;
        if let Some(workflow) = &self.trigger.workflow {
            write!(f, " {workflow}")?;
        }
        f.write_char('\n')?;
        if !self.trigger.workflows.is_empty() {
            writeln!(
                f,
                "Monitor: {} (timeout {})",
                self.trigger.workflows.join(", "),
                self.trigger.timeout
            )?;
        }
        for target in self.targets {
            match target {
                Target::GithubRelease {
                    name,
                    assets,
                    targets,
                    ..
                } => {
                    writeln!(f, "Publish {name} (GitHub release)")?;
                    for asset in assets {
                        let asset = asset.replace("{version}", &self.next);
                        if asset.contains("{target}") {
                            for target in targets {
                                writeln!(f, "  {}", asset.replace("{target}", target))?;
                            }
                        } else {
                            writeln!(f, "  {asset}")?;
                        }
                    }
                }
                Target::HomebrewTap {
                    name,
                    repo,
                    formula,
                    ..
                } => {
                    let merge = if self.merge_targets.contains(&name.as_str()) {
                        ", merge after checks"
                    } else {
                        ""
                    };
                    writeln!(f, "Publish {name} (Homebrew {repo}/{formula}{merge})")?;
                }
            }
        }
        Ok(())
    }
}

pub struct PlanOpts<'a> {
    pub repo: &'a str,
    pub release: &'a Release,
    pub revision: u64,
    pub today: NaiveDate,
    pub part: Option<Part>,
    pub merge: Option<&'a str>,
}

pub async fn plan<'a, G: Gh>(
    gh: &ReadOnly<G>,
    app: Option<&ReadOnly<G>>,
    settings: &Settings,
    opts: PlanOpts<'a>,
) -> Result<Plan<'a>> {
    let fork = released_back(settings, opts.repo);
    let forge = forge::for_repo(gh, settings, opts.repo)?;
    let public = if fork {
        Some(forge::for_resolved(
            Some(app.ok_or_else(|| invalid("missing public tag reader"))?),
            publication_target(settings, opts.repo)?,
            Default::default(),
        )?)
    } else {
        None
    };
    plan_snapshot(&forge, public.as_ref(), opts).await
}

async fn plan_snapshot<'a, G: Gh>(
    forge: &Adapter<'_, G>,
    public: Option<&Adapter<'_, G>>,
    opts: PlanOpts<'a>,
) -> Result<Plan<'a>> {
    let PlanOpts {
        repo,
        release,
        revision,
        today,
        part,
        merge,
    } = opts;
    check_repo(repo)?;
    let merge_targets: Vec<_> = release
        .targets
        .iter()
        .filter_map(|target| match target {
            Target::HomebrewTap {
                name,
                merge: default,
                ..
            } if *default || merge == Some(name) => Some(name.as_str()),
            _ => None,
        })
        .collect();
    if let Some(name) = merge
        && !merge_targets.contains(&name)
    {
        return Err(invalid("--merge must name a configured Homebrew target"));
    }

    let read_main = || async {
        forge
            .landing_main_head(repo)
            .await
            .map_err(redacted_gh_error("could not read current main commit"))
    };
    let main = read_main().await?;
    let (first, rest) = release
        .version
        .sources
        .split_first()
        .ok_or_else(|| invalid("release version has no sources"))?;
    let read = async |source: &Source| {
        let text = forge
            .version_file(repo, &main, source.path())
            .await
            .map_err(redacted_gh_error("could not read version source"))?;
        source.read(&text)
    };
    let current = read(first).await?;
    for source in rest {
        if read(source).await? != current {
            return Err(invalid(format!(
                "release version differs between {} and {}",
                first.path(),
                source.path()
            )));
        }
    }

    let mut tags = forge
        .version_tags(repo)
        .await
        .map_err(redacted_gh_error("could not read release tags"))?;
    if let Some(public) = public {
        tags.extend(
            public
                .version_tags(repo)
                .await
                .map_err(redacted_gh_error("could not read public release tags"))?,
        );
    }
    let next = release
        .version
        .next(&current, tags.iter().map(String::as_str), today, part)?;
    let tag = release.version.tag.replace("{version}", &next);
    if !valid_tag(&tag) {
        return Err(invalid("computed release tag is invalid"));
    }
    if read_main().await? != main {
        return Err(invalid(
            "main advanced while planning the release; rerun the dry run",
        ));
    }

    Ok(Plan {
        repo,
        release: release.name(repo),
        config_revision: revision,
        main,
        current,
        next,
        scheme: release.version.scheme,
        tag,
        files: release.version.sources.iter().map(Source::path).collect(),
        trigger: &release.trigger,
        targets: &release.targets,
        merge_targets,
    })
}

/// The version journal is authoritative even when another import lands while
/// release back is pending. Recover the original release.toml at the pinned base.
#[derive(Default, Deserialize)]
pub struct PublicationPlan {
    pub name: Option<String>,
    #[serde(default)]
    pub merge_targets: Vec<String>,
    revision: Option<u64>,
    base: Option<String>,
    target: Option<TargetIdentity>,
    public_target: Option<TargetIdentity>,
}

/// A newer import may even have removed the selected entry. Only a landed
/// version or a merged PR can recover it. Open PRs still require the active import.
pub async fn recover_config(
    gh: &exec::GhCli,
    settings: &Settings,
    repo: &str,
    name: Option<&str>,
    record: &crate::release_back::version::VersionRecord,
    active: &mut crate::release::Config,
    revision: u64,
) -> Result<u64> {
    if record.done
        || record.rest.get("revision").and_then(|v| v.as_u64()) == Some(revision)
        || record.rest.get("name").and_then(|v| v.as_str()) != Some(name.unwrap_or(repo))
    {
        return Ok(revision);
    }
    if record.landed.is_none() {
        let Some(pr) = record.rest.get("pr").and_then(|v| v.as_u64()) else {
            return Ok(revision);
        };
        if !forge::for_repo(gh, settings, repo)?
            .pull_identity(repo, pr)
            .await?
            .pr
            .merged
        {
            return Ok(revision);
        }
    }
    // Never pair recovered content with a later revision if the journal
    // changes between this read and acquiring the bump lock.
    let plan = PublicationPlan::load(gh, settings, repo, record, active, revision).await?;
    Ok(plan.revision.unwrap_or(revision))
}

impl PublicationPlan {
    pub async fn load<G: Gh>(
        gh: &G,
        settings: &Settings,
        repo: &str,
        record: &crate::release_back::version::VersionRecord,
        active: &mut crate::release::Config,
        revision: u64,
    ) -> Result<Self> {
        let plan: Self = serde_json::from_value(serde_json::Value::Object(record.rest.clone()))
            .map_err(|_| invalid("invalid recorded release plan"))?;
        let public = publication_target(settings, repo)?;
        if plan
            .target
            .as_ref()
            .is_some_and(|t| *t != TargetIdentity::of(&settings.resolved_repo(repo)))
            || plan
                .public_target
                .as_ref()
                .is_some_and(|t| *t != TargetIdentity::of(&public))
        {
            return Err(invalid(
                "recorded bump belongs to a different forge profile or repository",
            ));
        }
        if plan.revision.is_some_and(|v| v != revision) {
            let base = plan
                .base
                .as_deref()
                .ok_or_else(|| invalid("missing recorded release base"))?;
            let forge = forge::for_repo(gh, settings, repo)?;
            let text = forge.version_file(repo, base, "release.toml").await?;
            *active = crate::release::Config::parse(repo, &text)?;
        }
        Ok(plan)
    }
}

use forge::version_only::{file_contents, get};

#[cfg(test)]
mod tests;
