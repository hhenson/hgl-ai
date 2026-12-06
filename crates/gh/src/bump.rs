//! Plan a bump from an imported release configuration using read-only GitHub calls.

mod config;
mod execute;
mod files;
mod git;
mod preflight;
pub(crate) use git::resolved_git_url;
pub(crate) use git::{push_owner_tag, update_branch_if};
mod publish;
mod version_port;
pub(crate) use execute::allowed_bump_author;
pub use execute::{Execution, Report, execute};
#[cfg(test)]
pub(crate) use files::version_only;
pub(crate) use files::version_only_at;
pub(crate) use files::{Node as TreeNode, VersionReader, version_only_with};
pub use version_port::GhVersionPort;
mod version;

use std::fmt::{self, Write as _};

use base64::Engine as _;
use chrono::NaiveDate;
use hgl_ai_proto::repo_key;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::exec::{self, Gh, ReadOnly};
use crate::forge::{ForgeProvider, ResolvedRepo};
use crate::{Error, Result, Settings, invalid, redacted_gh_error};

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
}

/// Resolved GitHub repository target for release planning, execution, and tag push.
pub(crate) struct BumpRepo {
    pub(crate) resolved: ResolvedRepo,
    host: String,
}

impl BumpRepo {
    pub(crate) fn resolve(s: &Settings, repo: &str) -> Result<Self> {
        Self::from_resolved(s.resolved_repo(repo))
    }

    /// A GitHub target already resolved, such as the public side of a released-back repository.
    pub(crate) fn from_resolved(resolved: ResolvedRepo) -> Result<Self> {
        if resolved.provider != ForgeProvider::Github {
            return Err(Error::Unsupported("bump".into()));
        }
        check_repo(&resolved.owner)?;
        check_repo(&resolved.repo)?;
        let host = exec::host_for_resolved(&resolved)?.to_owned();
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

    pub(crate) fn identity(&self) -> TargetIdentity {
        TargetIdentity {
            provider: self.resolved.provider,
            profile_id: self.resolved.profile_id.clone(),
            api_base: self.resolved.api_base.trim_end_matches('/').to_owned(),
            web_base: self.web_base().to_owned(),
            owner: self.resolved.owner.clone(),
            repo: self.resolved.repo.clone(),
        }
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
pub use preflight::release_variables_at_main;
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
pub(crate) async fn recorded_landing(
    bus: &hgl_ai_bus::Bus,
    repo: &str,
    pr: &crate::gate::Pr,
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
            && i.pr == Some(pr.number)
            && i.head.as_deref() == Some(pr.head.as_str())
            && i.base == main
            && pr.branch == format!("release-bump/{}/{}/{}", i.name, i.next, i.base)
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
    settings: &Settings,
    opts: PlanOpts<'a>,
) -> Result<Plan<'a>> {
    plan_snapshot(gh, settings, opts).await
}

async fn plan_snapshot<'a, G: Gh>(
    gh: &G,
    settings: &Settings,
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
    let target = BumpRepo::resolve(settings, repo)?;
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

    let api = target.api();
    let read_main = || async {
        target
            .main_head(gh)
            .await
            .map_err(redacted_gh_error("could not read current main commit"))
    };
    let main = read_main().await?;
    let (first, rest) = release
        .version
        .sources
        .split_first()
        .ok_or_else(|| invalid("release version has no sources"))?;
    let current = read_source(gh, &api, &main, first).await?;
    for source in rest {
        if read_source(gh, &api, &main, source).await? != current {
            return Err(invalid(format!(
                "release version differs between {} and {}",
                first.path(),
                source.path()
            )));
        }
    }

    let tags = tags(gh, &api).await?;
    let next = release.version.next(
        &current,
        tags.iter().map(|tag| tag.name.as_str()),
        today,
        part,
    )?;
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

async fn read_source<G: Gh>(gh: &G, api: &str, main: &str, source: &Source) -> Result<String> {
    source.read(&file_contents(gh, api, main, source.path()).await?)
}

async fn file_contents<G: Gh>(gh: &G, api: &str, at: &str, file_path: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct File {
        #[serde(rename = "type")]
        kind: String,
        encoding: String,
        content: String,
    }

    let path = format!("{api}/contents/{file_path}?ref={at}");
    let failed = || invalid("invalid GitHub version file response");
    // The Contents API base64-encodes files up to 1 MiB.
    let file: File = get(gh, &path, 2 << 20).await?;
    if file.kind != "file" || file.encoding != "base64" {
        return Err(failed());
    }
    let encoded: Vec<_> = file
        .content
        .bytes()
        .filter(|b| !matches!(b, b'\r' | b'\n'))
        .collect();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| failed())?;
    String::from_utf8(decoded).map_err(|_| failed())
}

#[derive(Deserialize)]
struct Tag {
    name: String,
}

async fn tags<G: Gh>(gh: &G, api: &str) -> Result<Vec<Tag>> {
    let output = gh
        .read_bounded(&format!("{api}/tags?per_page=100"), true, 4 << 20)
        .await
        .map_err(redacted_gh_error("could not read GitHub release tags"))?;
    let mut tags = Vec::new();
    for page in serde_json::Deserializer::from_str(&output).into_iter::<Vec<Tag>>() {
        tags.extend(page.map_err(|_| invalid("invalid GitHub tags response"))?);
    }
    Ok(tags)
}

async fn get<G: Gh, T: DeserializeOwned>(gh: &G, path: &str, limit: usize) -> Result<T> {
    let output = gh
        .read_bounded(path, false, limit)
        .await
        .map_err(redacted_gh_error("could not read release data from GitHub"))?;
    serde_json::from_str(&output).map_err(|_| invalid("invalid GitHub release planning response"))
}

#[cfg(test)]
mod tests;
