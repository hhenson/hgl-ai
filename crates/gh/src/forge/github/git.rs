//! Authenticated Git pushes bound to a resolved GitHub repository (`docs/design.md` §13,
//! hgl-ai#949). `crate::bump` re-exports these for callers and tests.

use std::path::Path;

use crate::exec::{self, BranchUpdate, BranchUpdated, GhCli};
use crate::forge::git::{run_authenticated, success, success_authenticated_for};
use crate::forge::version_only::{check_repo, valid_tag};
use crate::forge::{ForgeProvider, ResolvedRepo};
use crate::guard::Guard;
use crate::{Error, Result, invalid};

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
    check_repo(&resolved.owner)?;
    check_repo(&resolved.repo)?;
    hgl_ai_proto::check_head(commit)?;
    if !valid_tag(tag) {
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
    if super::main_head_at(gh, &main_ref_path).await? != main {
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

/// Move a branch of the remote from the commit it must still hold to `update.commit`, or
/// remove it, whatever else happened to it meanwhile. The old value travels in the push itself
/// (`--force-with-lease` with an explicit expected value) and the server refuses the update of
/// a ref that holds anything else. The commit is fetched by ID into an isolated bare
/// repository first; every guard is checked after that fetch and right before the push, which
/// is the write. A push that found the branch already holding the commit is reported as such,
/// not as an update this call made.
pub(crate) async fn update_branch_if(
    update: &BranchUpdate<'_>,
    token: &str,
    guards: &[Guard<'_>],
) -> Result<BranchUpdated> {
    hgl_ai_proto::check_head(update.expected)?;
    hgl_ai_proto::check_branch(update.branch).map_err(|_| invalid("invalid branch name"))?;
    let dir = tempfile::tempdir().map_err(|_| invalid("cannot create temporary Git repository"))?;
    let target = format!("refs/heads/{}", update.branch);
    let lease = format!("--force-with-lease={target}:{}", update.expected);
    let refspec = match update.commit {
        Some(commit) => {
            hgl_ai_proto::check_head(commit)?;
            fetch(dir.path(), update.url, commit, token).await?;
            format!("{commit}:{target}")
        }
        None => {
            success(
                dir.path(),
                &["init", "--bare", "--quiet", "--template="],
                None,
            )
            .await?;
            format!(":{target}")
        }
    };
    for guard in guards {
        guard.check("moving a branch conditionally").await?;
    }
    let out = run_authenticated(
        dir.path(),
        &["push", "--porcelain", &lease, "--", update.url, &refspec],
        None,
        Some(token),
    )
    .await?;
    if !out.status.success() {
        return Err(invalid("git push failed"));
    }
    // The porcelain flag of a ref that already held the commit is `=`.
    let stdout = String::from_utf8_lossy(&out.stdout);
    if stdout.lines().any(|line| line.starts_with('=')) {
        return Ok(BranchUpdated::AlreadyThere);
    }
    Ok(BranchUpdated::Done)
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

/// The branch moves only if the remote still holds the expected commit, whatever happened
/// to it meanwhile: a push beyond it, a rewind to an ancestor, a reset to the merge's other
/// parent. A plain fast-forward would accept the second and the third.
#[cfg(all(test, feature = "integration-tests"))]
#[tokio::test]
async fn real_git_moves_a_branch_only_from_the_expected_commit() {
    use std::process::Command;
    let work = tempfile::tempdir().unwrap();
    let origin = tempfile::tempdir().unwrap();
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir)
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
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(origin.path(), &["init", "--bare", "--quiet", "--template="]);
    git(work.path(), &["init", "--quiet", "--template="]);
    git(work.path(), &["commit", "--allow-empty", "-qm", "base"]);
    let base = git(work.path(), &["rev-parse", "HEAD"]);
    git(work.path(), &["commit", "--allow-empty", "-qm", "expected"]);
    let expected = git(work.path(), &["rev-parse", "HEAD"]);
    git(work.path(), &["commit", "--allow-empty", "-qm", "next"]);
    let next = git(work.path(), &["rev-parse", "HEAD"]);
    git(work.path(), &["checkout", "--quiet", "--detach", &expected]);
    git(work.path(), &["commit", "--allow-empty", "-qm", "beyond"]);
    let beyond = git(work.path(), &["rev-parse", "HEAD"]);
    let url = origin.path().to_str().unwrap();
    let publish = |branch: &str, commit: &str| {
        git(
            work.path(),
            &[
                "push",
                "--quiet",
                "--force",
                url,
                &format!("{commit}:refs/heads/{branch}"),
            ],
        );
    };
    let tip = |branch: &str| {
        git(
            origin.path(),
            &["rev-parse", &format!("refs/heads/{branch}")],
        )
    };
    publish("b", &expected);
    publish("side", &next);
    let update = |branch: &'static str, commit: Option<&str>, expected: &str| {
        let url = url.to_owned();
        let commit = commit.map(str::to_owned);
        let expected = expected.to_owned();
        async move {
            update_branch_if(
                &BranchUpdate {
                    url: &url,
                    branch,
                    commit: commit.as_deref(),
                    expected: &expected,
                    token: None,
                },
                "fixture",
                &[],
            )
            .await
        }
    };
    // Held as expected: moved.
    assert_eq!(
        update("b", Some(&next), &expected).await.unwrap(),
        BranchUpdated::Done
    );
    assert_eq!(tip("b"), next);
    // Already holding the commit: reported as such, not as an update made by this call.
    assert_eq!(
        update("b", Some(&next), &expected).await.unwrap(),
        BranchUpdated::AlreadyThere
    );
    // Pushed beyond the expected commit (to something other than the new commit), or set back
    // to an ancestor of it (which a plain fast-forward to `next` would accept): not moved.
    for held in [&beyond, &base] {
        publish("b", held);
        assert!(
            update("b", Some(&next), &expected).await.is_err(),
            "held {held}"
        );
        assert_eq!(tip("b"), *held);
    }
    // A removal names the commit the branch must still hold too.
    publish("gone", &expected);
    assert!(update("gone", None, &next).await.is_err());
    assert_eq!(tip("gone"), expected);
    assert_eq!(
        update("gone", None, &expected).await.unwrap(),
        BranchUpdated::Done
    );
    assert!(
        Command::new("git")
            .current_dir(origin.path())
            .args(["rev-parse", "--verify", "--quiet", "refs/heads/gone"])
            .output()
            .unwrap()
            .stdout
            .is_empty()
    );
}
