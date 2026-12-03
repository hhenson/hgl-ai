//! Push a lightweight tag from an isolated bare repository with the owner's gh credential.
use std::path::Path;

use crate::{
    Error, Result,
    exec::{self, GhCli},
    forge::{ForgeProvider, ResolvedRepo},
    guard::Guard,
    invalid,
    train::history::{success, success_authenticated},
};

pub(crate) fn resolved_git_url(resolved: &ResolvedRepo, api_host: &str) -> Result<String> {
    if !resolved.clone_url.is_empty() {
        if exec::url_host(&resolved.clone_url).is_some_and(|h| h.eq_ignore_ascii_case(api_host)) {
            return Ok(resolved.clone_url.clone());
        }
        return Err(invalid(
            "release clone URL does not match resolved GitHub host",
        ));
    }
    if !resolved.web_base.is_empty()
        && exec::url_host(&resolved.web_base).is_some_and(|h| h.eq_ignore_ascii_case(api_host))
    {
        return Ok(format!(
            "{}/{}/{}.git",
            resolved.web_base.trim_end_matches('/'),
            resolved.owner,
            resolved.repo
        ));
    }
    Err(invalid(
        "release clone URL does not match resolved GitHub host",
    ))
}

pub(crate) async fn push_owner_tag(
    gh: &GhCli,
    resolved: &ResolvedRepo,
    tag: &str,
    commit: &str,
    main: &str,
    guard: Guard<'_>,
) -> Result<()> {
    if resolved.provider != ForgeProvider::Github {
        return Err(Error::Unsupported("push_release_tag".into()));
    }
    super::check_repo(&resolved.owner)?;
    super::check_repo(&resolved.repo)?;
    hgl_ai_proto::check_head(commit)?;
    if !super::valid_tag(tag) {
        return Err(invalid("invalid release tag"));
    }
    let api_host = exec::host_for_resolved(resolved)?;
    let url = resolved_git_url(resolved, api_host)?;
    let token = gh
        .token
        .as_deref()
        .ok_or_else(|| invalid("tag push requires the authenticated owner's credential"))?;
    match gh.token_host.as_deref() {
        Some(bound) if bound.eq_ignore_ascii_case(api_host) => {}
        Some(bound) => {
            return Err(Error::Auth(format!(
                "pinned owner GitHub credential for {bound} cannot push tag to {api_host}"
            )));
        }
        None => {
            return Err(Error::Auth(format!(
                "owner GitHub credential must be bound to {api_host} before pushing a release tag"
            )));
        }
    }
    let dir = tempfile::tempdir().map_err(|_| invalid("cannot create temporary Git repository"))?;
    fetch(dir.path(), &url, commit, token).await?;
    let main_ref_path = if resolved.is_default_github_api() {
        format!(
            "repos/{}/{}/git/ref/heads/main",
            resolved.owner, resolved.repo
        )
    } else {
        format!(
            "{}/repos/{}/{}/git/ref/heads/main",
            resolved.api_base.trim_end_matches('/'),
            resolved.owner,
            resolved.repo
        )
    };
    if crate::repo_config::main_head_at(gh, &main_ref_path).await? != main {
        return Err(invalid("main moved during tag preparation; rerun gh bump"));
    }
    guard.check("pushing owner-authorised tag").await?;
    push(dir.path(), &url, tag, commit, token).await
}

async fn fetch(path: &Path, url: &str, commit: &str, token: &str) -> Result<()> {
    success(path, &["init", "--bare", "--quiet", "--template="], None).await?;
    success_authenticated(
        path,
        &[
            "fetch",
            "--quiet",
            "--depth=1",
            "--no-tags",
            "--",
            url,
            commit,
        ],
        None,
        Some(token),
    )
    .await
}
async fn push(path: &Path, url: &str, tag: &str, commit: &str, token: &str) -> Result<()> {
    let target = format!("refs/tags/{tag}");
    // The empty expected value refuses to replace a tag created in the meantime.
    success_authenticated(
        path,
        &[
            "push",
            "--quiet",
            &format!("--force-with-lease={target}:"),
            "--",
            url,
            &format!("{commit}:{target}"),
        ],
        None,
        Some(token),
    )
    .await
}

#[cfg(all(test, feature = "integration-tests"))]
#[tokio::test]
async fn real_git_push_creates_only_a_missing_tag() {
    use std::process::Command;
    let origin = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(origin.path())
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "--quiet", "--template="]);
    git(&["commit", "--allow-empty", "-qm", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    git(&["commit", "--allow-empty", "-qm", "bump"]);
    let merged = git(&["rev-parse", "HEAD"]);
    let clone = tempfile::tempdir().unwrap();
    let url = origin.path().to_str().unwrap();
    fetch(clone.path(), url, &merged, "fixture").await.unwrap();
    push(clone.path(), url, "v2", &merged, "fixture")
        .await
        .unwrap();
    assert_eq!(git(&["rev-parse", "refs/tags/v2"]), merged);
    git(&["tag", "v1", &base]);
    assert!(
        push(clone.path(), url, "v1", &merged, "fixture")
            .await
            .is_err()
    );
    assert_eq!(git(&["rev-parse", "refs/tags/v1"]), base);
}
