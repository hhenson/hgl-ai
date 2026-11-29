//! Isolated Git history checks for train branch building.
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use crate::{Error, Result};

#[derive(Debug, PartialEq, Eq)]
pub enum Prediction {
    Contained,
    Clean(String),
    Conflict,
}

/// Fetch the two exact commits into a disposable bare repository and predict their merge.
/// Git's stderr and the remote URL are deliberately omitted from errors.
pub async fn predict(url: &str, head: &str, ahead: &str) -> Result<Prediction> {
    for sha in [head, ahead] {
        hgl_ai_proto::check_head(sha)?;
    }
    let dir = tempfile::tempdir().map_err(crate::io_err("create Git scratch"))?;
    let path = dir.path();
    success(
        path,
        &[
            "init",
            "--bare",
            "--quiet",
            "--template=",
            "--object-format=sha1",
        ],
        None,
    )
    .await?;
    success(
        path,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-auto-gc",
            "--",
            url,
            head,
            ahead,
        ],
        None,
    )
    .await?;
    let ancestor = run(path, &["merge-base", "--is-ancestor", ahead, head], None).await?;
    match ancestor.status.code() {
        Some(0) => return Ok(Prediction::Contained),
        Some(1) => (),
        _ => return Err(Error::Invalid("git merge-base failed".into())),
    }
    let merged = run(
        path,
        &["merge-tree", "--write-tree", head, ahead],
        Some(head),
    )
    .await?;
    match merged.status.code() {
        Some(0) => {
            let output = String::from_utf8(merged.stdout)
                .map_err(|_| Error::Invalid("git merge-tree gave invalid output".into()))?;
            let tree = output.lines().next().unwrap_or_default();
            hgl_ai_proto::check_head(tree)?;
            Ok(Prediction::Clean(tree.to_string()))
        }
        Some(1) => Ok(Prediction::Conflict),
        _ => Err(Error::Invalid("git merge-tree failed".into())),
    }
}

async fn success(path: &Path, args: &[&str], source: Option<&str>) -> Result<()> {
    if run(path, args, source).await?.status.success() {
        Ok(())
    } else {
        Err(Error::Invalid(format!("git {} failed", args[0])))
    }
}

async fn run(path: &Path, args: &[&str], source: Option<&str>) -> Result<Output> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.current_dir(path)
        .arg("--git-dir=.")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_GRAFT_FILE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_SHALLOW_FILE")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if args[0] != "fetch" {
        cmd.args(["-c", "core.attributesFile=/dev/null"])
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_ATTR_SOURCE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", path.join("unused-global-config"))
            .env("GIT_ATTR_NOSYSTEM", "1");
    }
    if let Some(source) = source {
        cmd.arg(format!("--attr-source={source}"));
    }
    tokio::time::timeout(Duration::from_secs(60), cmd.args(args).output())
        .await
        .map_err(|_| Error::Invalid(format!("git {} timed out", args[0])))?
        .map_err(|_| Error::Invalid(format!("could not run git {}", args[0])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    struct Repo(tempfile::TempDir);
    impl Repo {
        fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .current_dir(self.0.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", self.0.path().join("no-config"))
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().into()
        }
        fn commit(&self, file: &str, text: &str) -> String {
            std::fs::write(self.0.path().join(file), text).unwrap();
            self.git(&["add", file]);
            self.git(&["commit", "-qm", "test"]);
            self.git(&["rev-parse", "HEAD"])
        }
    }

    #[tokio::test]
    async fn predicts_contained_clean_and_conflict() {
        let repo = Repo(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "--template=", "-b", "main"]);
        let base = repo.commit("shared", "base\n");
        repo.git(&["switch", "-qc", "car"]);
        let car = repo.commit("shared", "car\n");
        repo.git(&["switch", "-q", "main"]);
        let clean = repo.commit("other", "other\n");
        let url = repo.0.path().to_str().unwrap();
        assert_eq!(
            predict(url, &car, &base).await.unwrap(),
            Prediction::Contained
        );
        assert!(matches!(
            predict(url, &car, &clean).await.unwrap(),
            Prediction::Clean(_)
        ));
        let conflict = repo.commit("shared", "main\n");
        assert_eq!(
            predict(url, &car, &conflict).await.unwrap(),
            Prediction::Conflict
        );
    }
}
