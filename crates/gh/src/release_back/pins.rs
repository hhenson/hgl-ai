//! FORGE-8 pin checks:
//! 1. A release is refused when its tree pins a commit of another fleet repository that is
//!    not reachable from that repository's last confirmed release on public.
//! 2. A squash release of a repository is refused while the fork `main` of any fleet
//!    repository pins one of its commits that its confirmed public release does not reach.
//!    Every fleet repository's pins are read; an incomplete read refuses.

use std::collections::BTreeMap;

use hgl_ai_config::Pin;
use hgl_ai_proto::repo_key;

use super::git::ReleaseWorkspace;
use super::port::ReleaseForgePort;
use super::store::ReleaseStore;
use crate::{Result, invalid, short};

/// Configuration and service handles needed to evaluate FORGE-8 pin rules.
pub struct PinContext<'a> {
    pub fleet_repos: &'a [String],
    pub wrapper: &'a str,
    pub wrapper_pins: &'a [Pin],
    pub repo_pins: &'a BTreeMap<String, BTreeMap<String, String>>,
    pub known_owners: &'a [&'a str],
    pub fork_port: &'a dyn ReleaseForgePort,
    pub public_port: &'a dyn ReleaseForgePort,
    pub store: &'a dyn ReleaseStore,
    pub branch: &'a str,
}

/// Verified pin checked during release-back preparation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CheckedPin {
    pub path: String,
    pub repo: String,
    pub commit: String,
    pub public_release: String,
}

enum PinResolution {
    Fleet(String),
    External,
    MissingMetadata,
}

/// Verify that every fleet gitlink in `commit`'s tree is reachable from that repository's
/// last confirmed release on the public repository (FORGE-8).
pub async fn check_pins(
    repo: &str,
    commit: &str,
    ws: &ReleaseWorkspace,
    ctx: &PinContext<'_>,
) -> Result<Vec<CheckedPin>> {
    let gitlinks = ws.gitlinks_of(commit).await?;
    if gitlinks.is_empty() {
        return Ok(Vec::new());
    }
    let gitmodules = ws.read_gitmodules(commit).await?.unwrap_or_default();

    let mut checked = Vec::new();
    let mut cached_workspaces: BTreeMap<String, (ReleaseWorkspace, String)> = BTreeMap::new();

    for (path, pinned_sha) in gitlinks {
        let target_repo = match resolve_pinned_fleet_repo(repo, &path, &gitmodules, ctx) {
            PinResolution::Fleet(r) => r,
            PinResolution::External => continue,
            PinResolution::MissingMetadata => {
                return Err(invalid(format!(
                    "FORGE-8: incomplete pin inventory — gitlink {path} in {repo} has no .gitmodules entry or pin mapping"
                )));
            }
        };
        if repo_key(&target_repo) == repo_key(repo) {
            continue;
        }
        let target_key = repo_key(&target_repo);
        if !cached_workspaces.contains_key(&target_key) {
            let confirmed_head = load_target_confirmed_public(&target_key, ctx).await?;
            let target_ws = ReleaseWorkspace::new().await?;
            let public_ep = ctx.public_port.git_endpoint(&target_key)?;
            let fetched = target_ws
                .fetch_branch(&public_ep, ctx.branch, "refs/remotes/public/main")
                .await?;
            let Some(public_main) = fetched else {
                return Err(invalid(format!(
                    "FORGE-8: pin {path} -> {target_key}@{}: {target_key} has no public {} branch",
                    short(&pinned_sha),
                    ctx.branch
                )));
            };
            let release_head = match confirmed_head {
                Some(recorded) => {
                    if recorded != public_main {
                        return Err(invalid(format!(
                            "FORGE-8: pinned repository {target_key}: public {} ({}) disagrees with confirmed release record ({})",
                            ctx.branch,
                            short(&public_main),
                            short(&recorded)
                        )));
                    }
                    recorded
                }
                None => public_main,
            };
            cached_workspaces.insert(target_key.clone(), (target_ws, release_head));
        }

        let (target_ws, release_head) = &cached_workspaces[&target_key];
        if !target_ws.is_ancestor(&pinned_sha, release_head).await? {
            return Err(invalid(format!(
                "FORGE-8: pin {path} -> {target_key}@{} is not reachable from {target_key}'s last confirmed release {}",
                short(&pinned_sha),
                short(release_head)
            )));
        }
        checked.push(CheckedPin {
            path,
            repo: target_key,
            commit: pinned_sha,
            public_release: release_head.clone(),
        });
    }

    Ok(checked)
}

/// Refuse a squash release of `repo` while any other fleet repository's fork `main` pins a
/// commit of `repo` that `repo`'s confirmed public release (`base_release`) does not reach.
///
/// Reads every fleet repository's fork `main`; an incomplete or unreadable tree refuses (FORGE-8).
pub async fn check_not_pinned_for_squash(
    repo: &str,
    base_release: &str,
    ws: &ReleaseWorkspace,
    ctx: &PinContext<'_>,
) -> Result<()> {
    let target_key = repo_key(repo);

    for other in ctx.fleet_repos {
        let other_key = repo_key(other);
        if other_key == target_key {
            continue;
        }
        let other_ws = ReleaseWorkspace::new().await?;
        let fork_ep = ctx.fork_port.git_endpoint(&other_key)?;
        let Some(other_head) = other_ws
            .fetch_branch_shallow(&fork_ep, ctx.branch, "refs/remotes/fork/main")
            .await?
        else {
            return Err(invalid(format!(
                "FORGE-8: incomplete pin inventory — fleet repository {other_key} has no fork {} branch",
                ctx.branch
            )));
        };
        let links = other_ws.gitlinks_of(&other_head).await?;
        if links.is_empty() {
            continue;
        }
        let gitmodules = other_ws
            .read_gitmodules(&other_head)
            .await?
            .unwrap_or_default();
        for (path, pinned_sha) in links {
            match resolve_pinned_fleet_repo(&other_key, &path, &gitmodules, ctx) {
                PinResolution::Fleet(pinned_repo) if repo_key(&pinned_repo) == target_key => {
                    if !ws.is_ancestor(&pinned_sha, base_release).await? {
                        return Err(invalid(format!(
                            "FORGE-8: cannot squash {target_key}: {other_key} fork {} pins {path} at {}, which is not reachable from {target_key}'s confirmed public release {}",
                            ctx.branch,
                            short(&pinned_sha),
                            short(base_release)
                        )));
                    }
                }
                PinResolution::Fleet(_) | PinResolution::External => {}
                PinResolution::MissingMetadata => {
                    return Err(invalid(format!(
                        "FORGE-8: incomplete pin inventory — gitlink {path} in {other_key} has no .gitmodules entry or pin mapping"
                    )));
                }
            }
        }
    }

    Ok(())
}

async fn load_target_confirmed_public(
    target_repo: &str,
    ctx: &PinContext<'_>,
) -> Result<Option<String>> {
    let Some((record, _)) = ctx.store.load_record(target_repo).await? else {
        return Ok(None);
    };
    Ok(record.confirmed.map(|c| c.release_commit))
}

fn resolve_pinned_fleet_repo(
    repo: &str,
    path: &str,
    gitmodules: &BTreeMap<String, String>,
    ctx: &PinContext<'_>,
) -> PinResolution {
    let repo_k = repo_key(repo);

    // 1. Explicit per-repo pin map.
    if let Some(target) = ctx.repo_pins.get(&repo_k).and_then(|m| m.get(path)) {
        return PinResolution::Fleet(repo_key(target));
    }

    // 2. `.gitmodules` URL matching against configured fleet repositories.
    if let Some(url) = gitmodules.get(path) {
        return match match_url_to_fleet_repo(url, ctx) {
            Some(matched) => PinResolution::Fleet(matched),
            None => PinResolution::External,
        };
    }

    // 3. Configured `[github] pins` (wrapper and intermediate `from` repositories).
    if repo_k == repo_key(ctx.wrapper) {
        for pin in ctx.wrapper_pins {
            if pin.path == path {
                if let Some(r) = &pin.repo {
                    return PinResolution::Fleet(repo_key(r));
                }
                if let Some(sub) = &pin.submodule
                    && let Some(r) = infer_fleet_repo_from_name(&pin.path, sub, ctx.fleet_repos)
                {
                    return PinResolution::Fleet(r);
                }
            }
        }
    } else {
        for pin in ctx.wrapper_pins {
            if let (Some(from_path), Some(sub)) = (&pin.from, &pin.submodule)
                && sub == path
            {
                let from_repo = ctx
                    .wrapper_pins
                    .iter()
                    .find(|q| &q.path == from_path)
                    .and_then(|q| q.repo.as_deref());
                if from_repo.is_some_and(|r| repo_key(r) == repo_k)
                    && let Some(r) = infer_fleet_repo_from_name(&pin.path, sub, ctx.fleet_repos)
                {
                    return PinResolution::Fleet(r);
                }
            }
        }
    }

    PinResolution::MissingMetadata
}

fn infer_fleet_repo_from_name(path: &str, sub: &str, fleet_repos: &[String]) -> Option<String> {
    let sub_base = sub.rsplit('/').next().unwrap_or(sub);
    for candidate in [path, sub_base] {
        let key = repo_key(candidate);
        if fleet_repos.iter().any(|r| repo_key(r) == key) {
            return Some(key);
        }
    }
    None
}

fn normalize_git_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    trimmed
        .strip_suffix(".git")
        .unwrap_or(trimmed)
        .to_ascii_lowercase()
}

fn match_url_to_fleet_repo(url: &str, ctx: &PinContext<'_>) -> Option<String> {
    let norm = normalize_git_url(url);

    // Direct match against any configured fleet repository's public or fork endpoint URL.
    for candidate in ctx.fleet_repos {
        let key = repo_key(candidate);
        for ep in [
            ctx.public_port.git_endpoint(&key).ok(),
            ctx.fork_port.git_endpoint(&key).ok(),
        ]
        .into_iter()
        .flatten()
        {
            if normalize_git_url(&ep.url) == norm {
                return Some(key);
            }
        }
    }

    // Parse `(optional_owner, repo_name)` from HTTP(S), SSH (`git@host:owner/repo`), or relative/local path.
    let (owner_opt, name) = parse_url_owner_and_repo(url)?;
    let name_key = repo_key(&name);
    if !ctx.fleet_repos.iter().any(|r| repo_key(r) == name_key) {
        return None;
    }
    if let Some(owner) = owner_opt
        && !ctx.known_owners.is_empty()
        && !ctx
            .known_owners
            .iter()
            .any(|o| !o.is_empty() && o.eq_ignore_ascii_case(&owner))
    {
        return None;
    }
    Some(name_key)
}

fn parse_url_owner_and_repo(url: &str) -> Option<(Option<String>, String)> {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let parsed = reqwest::Url::parse(trimmed).ok()?;
        let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
        let repo = segments
            .last()?
            .strip_suffix(".git")
            .unwrap_or(segments.last()?);
        let owner = if segments.len() >= 2 {
            Some(segments[segments.len() - 2].to_string())
        } else {
            None
        };
        return (!repo.is_empty()).then(|| (owner, repo.to_string()));
    }
    if let Some((_, rest)) = trimmed.split_once(':')
        && !trimmed.starts_with("file://")
        && !trimmed.starts_with('/')
    {
        let segments: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        let repo = segments
            .last()?
            .strip_suffix(".git")
            .unwrap_or(segments.last()?);
        let owner = if segments.len() >= 2 {
            Some(segments[segments.len() - 2].to_string())
        } else {
            None
        };
        return (!repo.is_empty()).then(|| (owner, repo.to_string()));
    }
    // Local path or relative URL (`../lib.git`, `/path/to/lib.git`, `file:///path/to/lib.git`).
    let path_part = trimmed.strip_prefix("file://").unwrap_or(trimmed);
    let last = path_part.rsplit('/').next()?;
    let repo = last.strip_suffix(".git").unwrap_or(last);
    (!repo.is_empty()).then(|| (None, repo.to_string()))
}
