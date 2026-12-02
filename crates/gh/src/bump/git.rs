//! Push a lightweight tag from an isolated bare repository with the owner's gh credential.
use std::path::Path;

use crate::{
    Result,
    exec::GhCli,
    guard::Guard,
    invalid,
    train::history::{success, success_authenticated},
};

pub(crate) async fn push_owner_tag(
    gh: &GhCli,
    full: &str,
    tag: &str,
    commit: &str,
    main: &str,
    guard: Guard<'_>,
) -> Result<()> {
    let (owner, repo) = full
        .split_once('/')
        .ok_or_else(|| invalid("invalid release repository"))?;
    super::check_repo(owner)?;
    super::check_repo(repo)?;
    hgl_ai_proto::check_head(commit)?;
    if !super::valid_tag(tag) {
        return Err(invalid("invalid release tag"));
    }
    let token = gh
        .token
        .as_deref()
        .ok_or_else(|| invalid("tag push requires the authenticated owner's credential"))?;
    let dir = tempfile::tempdir().map_err(|_| invalid("cannot create temporary Git repository"))?;
    let url = format!("https://github.com/{full}.git");
    fetch(dir.path(), &url, commit, token).await?;
    if crate::repo_config::main_head(gh, full).await? != main {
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
