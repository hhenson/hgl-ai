//! Service wiring for the release user and its socket-activated fleet signer (#1510).

use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{App, Scope, valid_token};
use crate::forge::http::{Http, Transport};
use hgl_ai_config::{Config, ResolvedProfile};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{Result, invalid};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Apps {
    release: App,
    fleet: App,
    socket: PathBuf,
}

pub struct ReleaseCredentials {
    http: Box<dyn Transport>,
    apps: Apps,
    profile: ResolvedProfile,
    repos: Vec<String>,
    push_file: PathBuf,
    api_file: PathBuf,
    publications: std::collections::BTreeMap<String, PathBuf>,
    tap: Option<Tap>,
}

// The socket selects one of two fixed grants. Neither the repositories nor
// permissions come from the client. Echo the selector to reject stale signers.
#[derive(Clone, Copy)]
#[repr(u8)]
enum Grant {
    Source = b'S',
    Tap = b'T',
}

struct Tap {
    repo: String,
    api: PathBuf,
    push: PathBuf,
}

impl ReleaseCredentials {
    /// The owner preflight compares the release mappings with the working-forge inventory.
    /// Keep staged configurations valid while the operator fills in candidate workflow/job pairs.
    pub fn verify_rollout(cfg: &Config) -> Result<()> {
        let mut problems = Vec::new();
        for (repo, fork) in cfg.resolve_forge_repos()? {
            let mapping = cfg.release.as_ref().and_then(|r| r.repos.get(&repo));
            if fork.provider.is_github() {
                if mapping.is_some() {
                    problems.push(format!("{repo}: GitHub-served repository in release.repos"));
                }
                continue;
            }
            match mapping {
                None => problems.push(format!("missing [release.repos.{repo}]")),
                Some(mapping)
                    if mapping.checks.is_empty()
                        || mapping
                            .checks
                            .iter()
                            .any(|c| c.workflow.trim().is_empty() || c.job.trim().is_empty()) =>
                {
                    problems.push(format!(
                        "release.repos.{repo}.checks needs workflow/job pairs"
                    ));
                }
                Some(_) => {}
            }
        }
        if !problems.is_empty() {
            return Err(invalid(problems.join("\n")));
        }
        Ok(())
    }

    pub fn load(cfg: &Config, path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|_| invalid("cannot read release App configuration"))?;
        let apps: Apps =
            toml::from_str(&text).map_err(|_| invalid("invalid release App configuration"))?;
        if apps.release.app_id == apps.fleet.app_id
            || apps.release.private_key == apps.fleet.private_key
            || [&apps.release, &apps.fleet]
                .iter()
                .any(|a| a.app_id == 0 || a.installation_id == 0 || !a.private_key.is_absolute())
            || !apps.socket.is_absolute()
        {
            return Err(invalid(
                "configure distinct Apps, their private key paths and the fleet signer socket",
            ));
        }
        let release = cfg
            .release
            .as_ref()
            .ok_or_else(|| invalid("configure [release]"))?;
        release.validate().map_err(invalid)?;
        let profile = cfg.resolve_forge_profile(
            release
                .profile
                .as_deref()
                .ok_or_else(|| invalid("configure release.profile"))?,
        )?;
        if !profile.provider.is_github()
            || !profile.api_base.starts_with("https://")
            || !profile.clone_url.starts_with("https://")
        {
            return Err(invalid(
                "release Apps require an explicit HTTPS GitHub profile",
            ));
        }
        let push = release
            .credentials
            .get(&profile.profile_id)
            .ok_or_else(|| invalid("configure the release profile push token file"))?;
        let api = release
            .api_token_file
            .as_ref()
            .ok_or_else(|| invalid("configure release.api_token_file"))?;
        let push = Path::new(push);
        let api = Path::new(api);
        if push == api
            || push.parent() != api.parent()
            || !push.is_absolute()
            || !api.is_absolute()
            || push
                .components()
                .chain(api.components())
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(invalid(
                "configure separate absolute runtime paths for both tokens",
            ));
        }
        if release.repos.is_empty() || release.identity.is_none() || release.reply_author.is_none()
        {
            return Err(invalid(
                "configure release.repos, release.identity and release.reply_author",
            ));
        }
        for (repo, mapping) in &release.repos {
            let fork = cfg.resolve_forge_repo(repo)?;
            let credential = release.credentials.get(&fork.profile_id);
            if fork.provider.is_github()
                || credential.is_none_or(|p| Path::new(p) == push || Path::new(p) == api)
                || mapping.public_url.is_some()
                || mapping.fork_url.is_some()
            {
                return Err(invalid(
                    "scheduled App releases require authenticated profile URLs and a separate Forgejo credential",
                ));
            }
        }
        // Keep the ordinary release-back grants unchanged. The tap gets its own
        // single-repository grants, and only on installations that opt in.
        let tap = &cfg.github.tap;
        let tap = match (&tap.api_token_file, &tap.push_token_file) {
            (None, None) => None,
            (Some(read), Some(write)) => {
                let files = [push, api, Path::new(read), Path::new(write)];
                if files.iter().enumerate().any(|(i, file)| {
                    file.parent() != push.parent()
                        || files[..i].contains(file)
                        || release
                            .credentials
                            .values()
                            .any(|p| Path::new(p) == *file && *file != push)
                }) || release.repos.contains_key(&tap.repo)
                {
                    return Err(invalid(
                        "tap tokens need distinct runtime files beside the release tokens and a separate repository",
                    ));
                }
                Some(Tap {
                    repo: tap.repo.clone(),
                    api: read.into(),
                    push: write.into(),
                })
            }
            _ => {
                return Err(invalid(
                    "configure both github.tap.api_token_file and push_token_file",
                ));
            }
        };
        Ok(Self {
            http: Box::new(Http::new()?),
            apps,
            profile,
            repos: release.repos.keys().cloned().collect(),
            push_file: push.into(),
            api_file: api.into(),
            publications: release
                .repos
                .iter()
                .filter_map(|(repo, mapping)| {
                    Some((
                        repo.clone(),
                        PathBuf::from(mapping.publication_token_file.as_ref()?),
                    ))
                })
                .collect(),
            tap,
        })
    }

    /// Mint separately from the socket service. Only the fleet signer needs
    /// access to its key, and only the named release destination is in scope.
    pub async fn publication_token(&self, repo: &str) -> Result<()> {
        let path = self
            .publications
            .get(repo)
            .ok_or_else(|| {
                invalid("configure a publication_token_file for this release repository")
            })?
            .as_path();
        if !path.is_absolute()
            || path == self.api_file
            || path == self.push_file
            || path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(invalid(
                "configure a separate absolute publication token path for a release repository",
            ));
        }
        // Atomic replacement follows parent symlinks, but replaces the final
        // directory entry itself. Resolve on this signer before minting and
        // write through the same resolved parent.
        let path = token_destination(path)?
            .ok_or_else(|| invalid("missing publication token directory"))?;
        let overlaps = |other: &Path| -> Result<bool> {
            Ok(token_destination(other)?.as_ref() == Some(&path))
        };
        for (name, other) in &self.publications {
            if name != repo && overlaps(other)? {
                return Err(invalid("publication token destinations must be distinct"));
            }
        }
        let tap_files = self.tap.iter().flat_map(|tap| [&tap.api, &tap.push]);
        for file in [&self.api_file, &self.push_file]
            .into_iter()
            .chain(tap_files)
        {
            if !overlaps(file)? {
                continue;
            }
            return Err(invalid(
                "publication token destination overlaps a release credential",
            ));
        }
        let token = self
            .apps
            .fleet
            .mint(
                self.http.as_ref(),
                Scope::Publication,
                &self.profile,
                &[repo.to_owned()],
            )
            .await?;
        write_token(&path, &token)
    }

    /// systemd Accept=yes supplies an already-connected AF_UNIX socket as stdin.
    /// The trusted configuration alone determines the scope of each grant.
    pub async fn serve(&self) -> Result<()> {
        let fd = std::io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|_| invalid("missing signer socket"))?;
        self.serve_on(UnixStream::from(fd)).await
    }

    fn repos_for(&self, grant: Grant) -> Result<&[String]> {
        match grant {
            Grant::Source => Ok(&self.repos),
            Grant::Tap => Ok(std::slice::from_ref(&self.tap()?.repo)),
        }
    }

    fn tap(&self) -> Result<&Tap> {
        self.tap
            .as_ref()
            .ok_or_else(|| invalid("configure both tap token files to refresh tap grants"))
    }

    async fn serve_on(&self, socket: UnixStream) -> Result<()> {
        let failed = |_| invalid("fleet signer needs a connected Unix socket");
        socket.peer_addr().map_err(failed)?;
        socket.set_nonblocking(true).map_err(failed)?;
        let mut socket = tokio::net::UnixStream::from_std(socket).map_err(failed)?;
        let request = tokio::time::timeout(Duration::from_secs(45), socket.read_u8())
            .await
            .map_err(|_| invalid("fleet signer request timed out"))?
            .map_err(failed)?;
        let (grant, scope) = match request {
            b'S' => (Grant::Source, Scope::FleetReplies),
            b'T' => (Grant::Tap, Scope::FleetTap),
            _ => return Err(invalid("unknown fleet signer request")),
        };
        let token = self
            .apps
            .fleet
            .mint(
                self.http.as_ref(),
                scope,
                &self.profile,
                self.repos_for(grant)?,
            )
            .await?;
        socket
            .write_all(format!("{}{token}\n", char::from(request)).as_bytes())
            .await
            .map_err(|_| invalid("could not deliver fleet token"))
    }

    /// Scheduled ticks never request or install tap grants.
    pub async fn refresh(&self, verify_only: bool) -> Result<()> {
        self.refresh_from(
            Grant::Source,
            verify_only,
            tokio::net::UnixStream::connect(&self.apps.socket),
        )
        .await
    }

    /// Explicit owner preparation, independent of the daily release-back tick.
    pub async fn refresh_tap(&self) -> Result<()> {
        self.refresh_from(
            Grant::Tap,
            false,
            tokio::net::UnixStream::connect(&self.apps.socket),
        )
        .await
    }

    async fn refresh_from(
        &self,
        grant: Grant,
        verify_only: bool,
        connect: impl Future<Output = std::io::Result<tokio::net::UnixStream>>,
    ) -> Result<()> {
        let push = self
            .apps
            .release
            .mint(
                self.http.as_ref(),
                Scope::ReleasePush,
                &self.profile,
                self.repos_for(grant)?,
            )
            .await?;
        let read_fleet = async {
            let mut socket = connect.await?;
            socket.write_u8(grant as u8).await?;
            let mut message = String::new();
            socket.take(4099).read_to_string(&mut message).await?;
            Ok::<_, std::io::Error>(message)
        };
        let message = tokio::time::timeout(Duration::from_secs(45), read_fleet)
            .await
            .map_err(|_| invalid("fleet signer timed out"))?
            .map_err(|_| invalid("could not read fleet signer socket"))?;
        let api = message
            .strip_prefix(char::from(grant as u8))
            .and_then(|line| line.strip_suffix('\n'))
            .filter(|t| valid_token(t) && *t != push)
            .ok_or_else(|| invalid("fleet signer returned an invalid grant"))?;
        if !verify_only {
            let (push_file, api_file) = match grant {
                Grant::Source => (&self.push_file, &self.api_file),
                Grant::Tap => (&self.tap()?.push, &self.tap()?.api),
            };
            write_token(push_file, &push)?;
            write_token(api_file, api)?;
        }
        Ok(())
    }
}

/// Only the selected directory must exist. The watcher runtime directory
/// and other repositories' directories may be absent between refreshes.
fn token_destination(path: &Path) -> Result<Option<PathBuf>> {
    let invalid_path = || invalid("cannot resolve runtime token destination");
    let parent = path.parent().ok_or_else(invalid_path)?;
    let name = path.file_name().ok_or_else(invalid_path)?;
    match parent.canonicalize() {
        Ok(parent) => Ok(Some(parent.join(name))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(invalid_path()),
    }
}

fn write_token(path: &Path, token: &str) -> Result<()> {
    let failed = |_| invalid("could not install runtime token file");
    let mut temp = tempfile::NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| invalid("invalid runtime token path"))?,
    )
    .map_err(failed)?;
    temp.write_all(token.as_bytes()).map_err(failed)?;
    temp.persist(path)
        .map_err(|_| invalid("could not replace runtime token file"))?;
    Ok(())
}

#[cfg(all(test, feature = "integration-tests"))]
mod live_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_config::ReleaseCheck;

    #[test]
    fn rollout_names_incomplete_fork_mappings_and_excludes_the_tap() {
        let mut cfg: Config =
            toml::from_str(include_str!("../../../../../../examples/release-back.toml")).unwrap();
        let fleet: toml::Value =
            toml::from_str(include_str!("../../../../../../examples/hgl-github.toml")).unwrap();
        let mut expected: Vec<String> = fleet["github"]["repos"].clone().try_into().unwrap();
        expected.sort();
        let mut actual = cfg.github.repos.clone();
        actual.sort();
        assert_eq!(actual, expected);
        let error = ReleaseCredentials::verify_rollout(&cfg)
            .unwrap_err()
            .to_string();
        for repo in cfg.release.as_ref().unwrap().repos.keys() {
            assert!(error.contains(&format!("release.repos.{repo}.checks")));
        }
        assert!(!error.contains("homebrew-hgraph"));

        for mapping in cfg.release.as_mut().unwrap().repos.values_mut() {
            mapping.checks.push(ReleaseCheck {
                workflow: "fixture.yml".into(),
                job: "fixture".into(),
            });
        }
        ReleaseCredentials::verify_rollout(&cfg).unwrap();
        let maps = &mut cfg.release.as_mut().unwrap().repos;
        maps.remove("hgl_std");
        maps.get_mut("hgl_core").unwrap().checks[0].job = " ".into();
        // A GitHub-served working repository is still excluded from release-back.
        cfg.github.repos.push("legacy".into());
        cfg.forge.as_mut().unwrap().repos.insert(
            "legacy".into(),
            hgl_ai_config::ForgeRepoOverride {
                profile: Some("github".into()),
                owner: None,
            },
        );
        maps.insert("legacy".into(), Default::default());
        let error = ReleaseCredentials::verify_rollout(&cfg)
            .unwrap_err()
            .to_string();
        for expected in [
            "missing [release.repos.hgl_std]",
            "release.repos.hgl_core.checks",
            "legacy: GitHub-served",
        ] {
            assert!(error.contains(expected), "{error}");
        }
    }
}
