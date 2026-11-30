//! Import a repository's release configuration and plan a bump using read-only GitHub calls.

mod config;
mod version;

use std::fmt::{self, Write as _};

use base64::Engine as _;
use chrono::NaiveDate;
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::repo_key;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::exec::{Gh, ReadOnly};
use crate::{Result, Settings, invalid, redacted_gh_error};

pub use config::{MAX_CONFIG_BYTES, ReleaseFile};
pub use version::Part;

use config::{Release, Scheme, Source, Target, Trigger, TriggerKind, check_repo, component};

pub fn parse_selector(selector: &str) -> Result<(String, Option<String>)> {
    let (repo, name) = match selector.split_once(':') {
        Some((repo, name)) if component(name) => (repo, Some(name.to_string())),
        Some(_) => return Err(invalid("expected a release selector REPO[:NAME]")),
        None => (selector, None),
    };
    check_repo(repo)?;
    Ok((repo_key(repo), name))
}

fn key(repo: &str) -> Result<String> {
    check_repo(repo)?;
    Ok(format!("release.{}", repo_key(repo)))
}

/// Validate before publishing a single revision. Replaying the same import keeps its revision.
pub async fn import(bus: &Bus, repo: &str, text: &str) -> Result<u64> {
    let key = key(repo)?;
    ReleaseFile::parse(text, &repo_key(repo))?;
    let before = bus.build_get(&key).await?;
    let bytes = text.as_bytes();
    if let Some(entry) = &before
        && entry.value == bytes
    {
        return Ok(entry.revision);
    }
    let expected = before.map_or(0, |entry| entry.revision);
    match bus.build_update(&key, bytes, expected).await {
        Err(conflict @ BusError::Conflict { .. }) => match bus.build_get(&key).await? {
            Some(entry) if entry.value == bytes => Ok(entry.revision),
            _ => Err(conflict.into()),
        },
        result => Ok(result?),
    }
}

pub async fn load(bus: &Bus, repo: &str) -> Result<(ReleaseFile, u64)> {
    let entry = bus
        .build_get(&key(repo)?)
        .await?
        .ok_or_else(|| invalid("no imported release configuration; use gh release import"))?;
    let text = std::str::from_utf8(&entry.value)
        .map_err(|_| invalid("release configuration is not UTF-8"))?;
    Ok((ReleaseFile::parse(text, &repo_key(repo))?, entry.revision))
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
    let PlanOpts {
        repo,
        release,
        revision,
        today,
        part,
        merge,
    } = opts;
    check_repo(repo)?;
    check_repo(&settings.owner)?;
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

    let api = format!("repos/{}", settings.full(repo));
    let main = main_at(gh, &api).await?;
    let (first, rest) = release
        .version
        .sources
        .split_first()
        .expect("validated sources");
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
    if !component(&tag) {
        return Err(invalid("computed release tag is invalid"));
    }
    if main_at(gh, &api).await? != main {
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

async fn main_at<G: Gh>(gh: &ReadOnly<G>, api: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Ref {
        object: Commit,
    }

    #[derive(Deserialize)]
    struct Commit {
        sha: String,
    }

    let reference: Ref = get(gh, &format!("{api}/git/ref/heads/main"), 16 << 10).await?;
    if hgl_ai_proto::check_head(&reference.object.sha).is_err() {
        return Err(invalid("GitHub returned an invalid main commit"));
    }
    Ok(reference.object.sha)
}

async fn read_source<G: Gh>(
    gh: &ReadOnly<G>,
    api: &str,
    main: &str,
    source: &Source,
) -> Result<String> {
    #[derive(Deserialize)]
    struct File {
        #[serde(rename = "type")]
        kind: String,
        encoding: String,
        content: String,
    }

    let path = format!("{api}/contents/{}?ref={main}", source.path());
    let failed = || {
        invalid(format!(
            "invalid GitHub file response for {}",
            source.path()
        ))
    };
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
    source.read(std::str::from_utf8(&decoded).map_err(|_| failed())?)
}

#[derive(Deserialize)]
struct Tag {
    name: String,
}

async fn tags<G: Gh>(gh: &ReadOnly<G>, api: &str) -> Result<Vec<Tag>> {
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

async fn get<G: Gh, T: DeserializeOwned>(gh: &ReadOnly<G>, path: &str, limit: usize) -> Result<T> {
    let output = gh
        .read_bounded(path, false, limit)
        .await
        .map_err(redacted_gh_error("could not read release data from GitHub"))?;
    serde_json::from_str(&output).map_err(|_| invalid("invalid GitHub release planning response"))
}

#[cfg(test)]
mod tests;
