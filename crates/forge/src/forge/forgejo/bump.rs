//! Forgejo has no Git data writes for creating a detached tree and commit. Use
//! the fleet writer's isolated bare Git workspace, never the lander's credential.
use super::{ForgejoForge, VersionReader, Versions, labels_of};
use crate::{
    Error, Result,
    forge::{
        Fence,
        bump::{StagedVersion, VersionChange},
        git::{GitEndpoint, GitWorkspace},
        release_back::basic_git_auth,
    },
    invalid,
};
use hgl_ai_config::CommitIdentity;

/// GitWorkspace binds the writer's HTTP header only on the repository
/// served by this API. In particular, SSH would use an ambient identity.
fn writer_endpoint(url: &str, api: &str, full: &str) -> bool {
    let Some(base) = api.trim_end_matches('/').strip_suffix("/api/v1") else {
        return false;
    };
    let url = url.trim_end_matches('/');
    crate::exec::https_origin_of(url).is_some()
        && url.strip_suffix(".git").unwrap_or(url) == format!("{base}/{full}")
}

impl ForgejoForge<'_> {
    fn version_remote(&self, repo: &str) -> Result<GitEndpoint> {
        if !repo.eq_ignore_ascii_case(&self.resolved.repo) || self.resolved.clone_url.is_empty() {
            return Err(Error::Unsupported(
                "version branch for another repository or missing clone URL".into(),
            ));
        }
        #[cfg(any(test, feature = "test-util"))]
        if std::path::Path::new(&self.resolved.clone_url).is_absolute()
            && crate::forge::test_transport::CURRENT
                .try_with(|_| ())
                .is_ok()
        {
            return Ok(GitEndpoint::unauthenticated(
                self.resolved.clone_url.clone(),
            ));
        }
        if !writer_endpoint(
            &self.resolved.clone_url,
            &self.resolved.api_base,
            &self.resolved.full_name(),
        ) {
            return Err(Error::Unsupported(
                "version branch requires the working repository's authenticated HTTPS endpoint"
                    .into(),
            ));
        }
        let token = self
            .token
            .as_deref()
            .ok_or_else(|| Error::Auth("no version branch credential".into()))?;
        Ok(GitEndpoint {
            url: self.resolved.clone_url.clone(),
            auth: basic_git_auth(token),
        })
    }

    pub(in crate::forge) async fn version_tags(&self, repo: &str) -> Result<Vec<String>> {
        let api = self.repo_api(repo)?;
        self.list("release tags", &format!("{api}/tags"))
            .await?
            .iter()
            .map(|t| {
                t["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .ok_or_else(|| invalid("invalid release tag response"))
            })
            .collect()
    }

    pub(in crate::forge) async fn version_file(
        &self,
        repo: &str,
        at: &str,
        path: &str,
    ) -> Result<String> {
        Versions {
            forge: self,
            api: self.repo_api(repo)?,
        }
        .file(at, path)
        .await
    }

    pub(in crate::forge) async fn release_blocked(&self, repo: &str) -> Result<bool> {
        let api = self.repo_api(repo)?;
        let items = self
            .list(
                "release blockers",
                &format!("{api}/issues?state=open&type=all"),
            )
            .await?;
        for item in items {
            if labels_of("release blocker", &item)?
                .iter()
                .any(|l| l.eq_ignore_ascii_case("release-blocker"))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(in crate::forge) async fn stage_version(
        &self,
        repo: &str,
        change: &VersionChange<'_>,
    ) -> Result<StagedVersion> {
        let remote = self.version_remote(repo)?;
        let ws = GitWorkspace::new().await?;
        ws.run_checked(
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--depth=1",
                "--",
                &remote.url,
                "refs/heads/main",
            ],
            Some(&remote),
            None,
        )
        .await?;
        let base = change.base;
        if ws.resolve_commit("FETCH_HEAD").await? != base {
            return Err(invalid("main advanced before staging the version change"));
        }
        ws.run_checked(&["read-tree", base], None, None).await?;
        for source in &change.release.version.sources {
            let path = source.path();
            let entry = ws
                .run_checked(&["ls-tree", base, "--", path], None, None)
                .await?;
            let (mode, blob) = match entry.split_whitespace().collect::<Vec<_>>().as_slice() {
                [mode @ ("100644" | "100755"), "blob", blob, found] if *found == path => {
                    (*mode, *blob)
                }
                _ => return Err(invalid("release version source must be a regular file")),
            };
            hgl_ai_proto::check_head(blob)?;
            let size = ws
                .run_checked(&["cat-file", "-s", blob], None, None)
                .await?;
            if !matches!(size.trim().parse::<usize>(), Ok(0..=1_048_576)) {
                return Err(invalid("release version file exceeds 1 MiB"));
            }
            let text = ws
                .run_checked(&["cat-file", "blob", blob], None, None)
                .await?;
            let content = source.rewrite(&text, change.current, change.next)?;
            let id = ws
                .run_checked(
                    &["hash-object", "-w", "--stdin"],
                    None,
                    Some(content.as_bytes()),
                )
                .await?;
            hgl_ai_proto::check_head(id.trim())?;
            ws.run_checked(
                &["update-index", "--cacheinfo", mode, id.trim(), path],
                None,
                None,
            )
            .await?;
        }
        let tree = ws.run_checked(&["write-tree"], None, None).await?;
        let identity = CommitIdentity {
            name: change.author.into(),
            email: format!("{}@hgl-ai.invalid", change.author),
        };
        let created = change
            .created
            .parse()
            .map_err(|_| invalid("invalid version commit date"))?;
        let head = ws
            .commit_tree(
                tree.trim(),
                &[base],
                &format!("Release {}\n", change.next),
                &identity,
                created,
            )
            .await?;
        Ok(StagedVersion {
            head,
            workspace: Some(ws),
        })
    }

    pub(in crate::forge) async fn publish_version_branch(
        &self,
        repo: &str,
        branch: &str,
        staged: &StagedVersion,
        fence: &Fence<'_>,
    ) -> Result<()> {
        let remote = self.version_remote(repo)?;
        let ws = staged
            .workspace
            .as_ref()
            .ok_or_else(|| invalid("missing staged version commit"))?;
        let reference = format!("refs/heads/{branch}");
        if ws.remote_ref(&remote, &reference).await?.is_none() {
            fence.check("creating bump branch").await?;
            ws.push_ref(&remote, staged.head(), &reference, Some(""))
                .await?;
        }
        if ws.remote_ref(&remote, &reference).await?.as_deref() != Some(staged.head()) {
            return Err(invalid("release branch already exists at another head"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::writer_endpoint;

    #[test]
    fn version_push_requires_the_writer_bound_https_repository() {
        let api = "https://forge.example.test/prefix/api/v1";
        let accepted = |url| writer_endpoint(url, api, "team/tool");
        assert!(accepted("https://forge.example.test/prefix/team/tool.git"));
        for url in [
            "git@forge.example.test:team/tool.git",
            "ssh://forge.example.test/team/tool.git",
            "https://other.example.test/prefix/team/tool.git",
            "https://forge.example.test/prefix/other/tool.git",
        ] {
            assert!(!accepted(url));
        }
    }
}
