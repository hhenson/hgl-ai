//! Push a lightweight tag from an isolated bare repository with the owner's gh credential.
use std::path::Path;

use crate::{
    Error, Result,
    exec::{self, GhCli},
    forge::{ForgeProvider, ResolvedRepo},
    guard::Guard,
    invalid,
    train::history::{success, success_authenticated_for},
};

/// Bind the authenticated Git destination strictly to the resolved HTTPS origin and repository
/// path (rejecting `http://`, port mismatches, foreign hosts/owners/repos, userinfo, queries,
/// fragments, and path traversal).
pub(crate) fn resolved_git_url(resolved: &ResolvedRepo) -> Result<String> {
    let expected_origin = if resolved.is_default_github_api() {
        exec::GITHUB_WEB_BASE
    } else {
        exec::https_origin_of(&resolved.api_base)
            .ok_or_else(|| invalid("release tag push requires an HTTPS forge API base"))?
    };
    let web_base = resolved.web_base.trim_end_matches('/');
    let expected_prefix = if !web_base.is_empty() {
        let Some(web_origin) = exec::https_origin_of(web_base) else {
            return Err(invalid("release web_base must be HTTPS for tag push"));
        };
        if !web_origin.eq_ignore_ascii_case(expected_origin) {
            return Err(invalid(
                "release web_base origin does not match resolved API origin",
            ));
        }
        web_base[web_origin.len()..].trim_end_matches('/')
    } else if resolved.is_default_github_api() {
        ""
    } else {
        let api_base = resolved.api_base.trim_end_matches('/');
        let api_path = api_base[expected_origin.len()..].trim_end_matches('/');
        api_path
            .strip_suffix("/api/v3")
            .or_else(|| api_path.strip_suffix("/v3"))
            .unwrap_or(api_path)
    };
    let expected_repo_path = format!("{expected_prefix}/{}/{}", resolved.owner, resolved.repo);

    let candidate = if !resolved.clone_url.is_empty() {
        resolved.clone_url.clone()
    } else {
        format!("{expected_origin}{expected_repo_path}.git")
    };
    if candidate.contains(['?', '#'])
        || candidate
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(invalid("invalid release clone URL"));
    }
    let Some(cand_origin) = exec::https_origin_of(&candidate) else {
        return Err(invalid(
            "release clone URL must use HTTPS and match resolved forge origin",
        ));
    };
    if !cand_origin.eq_ignore_ascii_case(expected_origin) {
        return Err(invalid(
            "release clone URL origin does not match resolved GitHub origin",
        ));
    }
    let path = &candidate[cand_origin.len()..];
    let lowered = path.to_ascii_lowercase();
    if lowered.contains("%2e")
        || lowered.contains("%2f")
        || lowered.contains("%5c")
        || path.split('/').any(|seg| seg == "..")
    {
        return Err(invalid("invalid release clone URL path"));
    }
    let trimmed = path.trim_end_matches('/');
    let without_git = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    if !without_git.eq_ignore_ascii_case(&expected_repo_path) {
        return Err(invalid(
            "release clone URL repository does not match resolved owner/repo",
        ));
    }
    Ok(candidate)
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
    let url = resolved_git_url(resolved)?;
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
    success_authenticated_for(
        path,
        url,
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
    success_authenticated_for(
        path,
        url,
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
