//! Version changes on GitHub and the public tag target.
use super::GithubForge;
use crate::forge::{
    Fence, ResolvedRepo,
    bump::{StagedVersion, VersionChange},
    version_only::{self, file_contents, get, tree},
};
use crate::{
    Error, Result,
    exec::{self, Gh},
    invalid,
};
use serde_json::{Value, json};

/// Load release credentials only for supported publication targets.
pub fn release_host(target: &ResolvedRepo) -> Result<&str> {
    if !target.provider.is_github() {
        return Err(Error::Unsupported("bump".into()));
    }
    exec::host_for_resolved(target)
}

fn sha(v: &Value) -> Result<&str> {
    v.as_str()
        .filter(|s| hgl_ai_proto::check_head(s).is_ok())
        .ok_or_else(|| invalid("GitHub returned an invalid commit or tree ID"))
}

#[derive(serde::Deserialize)]
struct Tag {
    name: String,
}

impl<G: Gh> GithubForge<'_, G> {
    pub(in crate::forge) async fn version_tags(&self, repo: &str) -> Result<Vec<String>> {
        let path = format!("repos/{}/tags?per_page=100", self.full(repo));
        let output = self.read_bounded_pages(&path, 4 << 20).await?;
        let mut tags = Vec::new();
        for page in serde_json::Deserializer::from_str(&output).into_iter::<Vec<Tag>>() {
            tags.extend(page.map_err(|_| invalid("invalid GitHub tags response"))?);
        }

        Ok(tags.into_iter().map(|t| t.name).collect())
    }

    pub(in crate::forge) async fn version_file(
        &self,
        repo: &str,
        at: &str,
        path: &str,
    ) -> Result<String> {
        let api = self.endpoint(&format!("repos/{}", self.full(repo)));
        version_only::file_contents(&self.scoped_gh(), &api, at, path).await
    }

    pub(in crate::forge) async fn release_blocked(&self, repo: &str) -> Result<bool> {
        let path = format!(
            "repos/{}/issues?state=open&labels=release-blocker&per_page=1",
            self.full(repo)
        );
        let items: Vec<Value> = get(&self.scoped_gh(), &self.endpoint(&path), 1 << 20).await?;
        Ok(!items.is_empty())
    }

    pub(in crate::forge) async fn stage_version(
        &self,
        repo: &str,
        change: &VersionChange<'_>,
        fence: &Fence<'_>,
    ) -> Result<StagedVersion> {
        let api = &self.endpoint(&format!("repos/{}", self.full(repo)));
        let gh = &self.scoped_gh();
        let VersionChange {
            base,
            current: old,
            next: new,
            author,
            created,
            release,
        } = *change;
        let parent: Value = get(gh, &format!("{api}/git/commits/{base}"), 1 << 20).await?;
        let original = tree(gh, api, base).await?;
        let mut edits = Vec::new();
        for source in &release.version.sources {
            let path = source.path();
            let mode = original
                .get(path)
                .filter(|n| n.kind == "blob" && matches!(n.mode.as_str(), "100644" | "100755"))
                .ok_or_else(|| invalid("release version source must be a regular file"))?;
            let content = source.rewrite(&file_contents(gh, api, base, path).await?, old, new)?;
            edits.push(json!({"path":path, "type":"blob", "mode":mode.mode, "content":content}));
        }

        fence.check("creating version-only tree").await?;
        let tree = exec::write_json(
            gh,
            "POST",
            &format!("{api}/git/trees"),
            &json!({"base_tree":sha(&parent["tree"]["sha"])?,"tree":edits}),
        )
        .await?;
        let identity = json!({"name":author,"email":format!("{author}@users.noreply.{}",exec::GITHUB_HOST),"date":created});
        fence.check("creating version-only commit").await?;
        let commit = exec::write_json(
            gh,
            "POST",
            &format!("{api}/git/commits"),
            &json!({
                "message":format!("Release {new}"),"tree":sha(&tree["sha"])?,
                "parents":[base],"author":identity,"committer":identity
            }),
        )
        .await?;
        Ok(StagedVersion {
            head: sha(&commit["sha"])?.to_owned(),
            workspace: None,
        })
    }

    pub(in crate::forge) async fn publish_version_branch(
        &self,
        repo: &str,
        branch: &str,
        staged: &StagedVersion,
        fence: &Fence<'_>,
    ) -> Result<()> {
        let api = format!("repos/{}", self.full(repo));
        let path = format!("{api}/git/ref/heads/{branch}");
        let lookup = || async {
            match self.read_bounded(&path, 1 << 20).await {
                Ok(text) => {
                    let value: Value = serde_json::from_str(&text)
                        .map_err(|_| invalid("invalid branch response"))?;
                    Ok(Some(sha(&value["object"]["sha"])?.to_owned()))
                }
                Err(Error::BoundedReadNotFound) => Ok(None),
                Err(e) => Err(e),
            }
        };
        if lookup().await?.is_none() {
            fence.check("creating bump branch").await?;
            self.write_json(
                "POST",
                &format!("{api}/git/refs"),
                &json!({"ref":format!("refs/heads/{branch}"),"sha":staged.head}),
            )
            .await?;
        }
        if lookup().await?.as_deref() != Some(staged.head()) {
            return Err(invalid("release branch already exists at another head"));
        }
        Ok(())
    }
}
