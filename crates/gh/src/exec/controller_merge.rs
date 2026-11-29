//! The only requests that carry the controller's GitHub credential.
use std::fs::OpenOptions;
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::process::Stdio;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{GhCli, Output};
use crate::{Error, Result};

/// Constructed at the gate from an exact head. Callers cannot supply an endpoint,
/// command-line options or an arbitrary request body.
pub struct MergeRequest {
    pub(crate) pull: String,
    pub(crate) number: u64,
    pub(crate) owner: String,
    pub(crate) head: String,
}

#[derive(Clone, Copy)]
pub enum LandingWrite {
    Approve,
    Merge,
}

impl MergeRequest {
    pub(crate) fn new(full: &str, number: u64, head: &str) -> Result<Self> {
        let (owner, repo) = full
            .split_once('/')
            .ok_or_else(|| crate::invalid("invalid pull request merge target"))?;
        let valid = [owner, repo]
            .iter()
            .all(|s| hgl_ai_proto::build::check_repo(s).is_ok());
        if !valid || number == 0 || hgl_ai_proto::check_head(head).is_err() {
            return Err(crate::invalid("invalid pull request merge target"));
        }
        Ok(Self {
            number,
            pull: format!("repos/{full}/pulls/{number}"),
            owner: owner.to_owned(),
            head: head.to_owned(),
        })
    }

    pub(crate) fn args(&self, write: LandingWrite) -> Vec<String> {
        match write {
            LandingWrite::Approve => super::json_args("POST", &format!("{}/reviews", self.pull)),
            LandingWrite::Merge => super::json_args("PUT", &format!("{}/merge-async", self.pull)),
        }
    }

    pub(crate) fn body(&self, write: LandingWrite) -> Vec<u8> {
        match write {
            LandingWrite::Approve => serde_json::json!({"event":"APPROVE", "commit_id": self.head}),
            LandingWrite::Merge => crate::merge::body(&self.head),
        }
        .to_string()
        .into_bytes()
    }
}

fn credential_error() -> Error {
    Error::Auth("merge needs the merge token (see install.md)".into())
}

fn read_token(configured: Option<&str>) -> Result<String> {
    let path = hgl_ai_config::expand(configured.ok_or_else(credential_error)?)
        .map_err(|_| credential_error())?;
    if !path.is_absolute() {
        return Err(credential_error());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| credential_error())?;
    let metadata = file.metadata().map_err(|_| credential_error())?;
    // SAFETY: geteuid only reads the process's effective user ID.
    let uid = unsafe { libc::geteuid() };
    if !metadata.is_file() || metadata.mode() & 0o7777 != 0o600 || metadata.uid() != uid {
        return Err(credential_error());
    }
    let mut buf = String::new();
    file.take(4097)
        .read_to_string(&mut buf)
        .map_err(|_| credential_error())?;
    let value = buf.trim();
    if buf.len() > 4096 || value.is_empty() || !value.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(credential_error());
    }
    Ok(value.to_owned())
}

pub(super) async fn submit(
    gh: &GhCli,
    request: &MergeRequest,
    write: LandingWrite,
) -> Result<Output> {
    let token = read_token(gh.merge_token_file.as_deref())?;
    let failed = || crate::invalid("could not complete the controller merge request");
    let mut child = tokio::process::Command::new(&gh.program)
        .args(request.args(write))
        .args(["--hostname", "github.com"])
        .env("GH_TOKEN", &token)
        .env("GH_PROMPT_DISABLED", "1")
        .env_remove("GH_DEBUG")
        .env_remove("GH_FORCE_TTY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| failed())?;

    // A closed pipe or timeout can follow an accepted PUT. Leave the intent for
    // read-back on retry. Never report the child environment or its raw diagnostics.
    const LIMIT: u64 = 64 * 1024;
    let read = async |pipe: &mut (dyn tokio::io::AsyncRead + Unpin + Send)| {
        let mut bytes = Vec::new();
        pipe.take(LIMIT + 1).read_to_end(&mut bytes).await?;
        if bytes.len() > LIMIT as usize {
            return Err(std::io::Error::other("oversize merge response"));
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    let mut stdin = child.stdin.take().expect("piped");
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let body = request.body(write);
    let (status, stdout, stderr, ()) = tokio::time::timeout(gh.timeout, async {
        tokio::try_join!(
            child.wait(),
            read(&mut stdout),
            read(&mut stderr),
            async move { stdin.write_all(&body).await }
        )
    })
    .await
    .map_err(|_| failed())?
    .map_err(|_| failed())?;
    if stdout.contains(&token) || stderr.contains(&token) {
        return Err(failed());
    }
    Ok(Output {
        ok: status.success(),
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};

    const HEAD: &str = "1111111111111111111111111111111111111111";

    fn fixture(dir: &std::path::Path, script: &str) -> GhCli {
        let credential = dir.join("credential");
        fs::write(&credential, "controller-example").unwrap();
        fs::set_permissions(&credential, Permissions::from_mode(0o600)).unwrap();
        let draft = dir.join("script");
        let program = dir.join("gh");
        fs::write(&draft, format!("#!/bin/sh\nset -eu\n{script}")).unwrap();
        // Avoid a parallel fork inheriting an open writer to the executable.
        assert!(
            std::process::Command::new("cp")
                .args([&draft, &program])
                .status()
                .unwrap()
                .success()
        );
        fs::set_permissions(&program, Permissions::from_mode(0o700)).unwrap();
        GhCli {
            program: program.display().to_string(),
            token: Some("bot-example".into()),
            merge_token_file: Some(credential.display().to_string()),
            ..GhCli::default()
        }
    }

    #[tokio::test]
    async fn only_exact_head_approval_and_merge_receive_the_controller_credential() {
        use crate::exec::{self, Gh};
        use crate::merge::{self, Merge};
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let mut gh = fixture(
            dir.path(),
            r#"
case "$*" in
  "api --method GET --hostname github.com --paginate -- repos/o/r/pulls/7/reviews?per_page=100")
    test "$GH_TOKEN" = bot-example
    echo '[]' ;;
  "api --method GET --hostname github.com -- repos/o/r/pulls/7")
    test "$GH_TOKEN" = bot-example
    echo '{"number":7,"state":"open","draft":false,"base":{"ref":"main","sha":"2222222222222222222222222222222222222222"},"head":{"sha":"1111111111111111111111111111111111111111"}}' ;;
  "api -X POST repos/o/r/pulls/7/reviews --input - --hostname github.com")
    test "$GH_TOKEN" = controller-example
    body=$(cat)
    case "$body" in *'"commit_id":"1111111111111111111111111111111111111111"'*'"event":"APPROVE"'*) ;; *) exit 1 ;; esac
    echo '{"user":{"login":"o"},"state":"APPROVED","commit_id":"1111111111111111111111111111111111111111"}' ;;
  "api -X PUT repos/o/r/pulls/7/merge-async --input - --hostname github.com")
    test "$GH_TOKEN" = controller-example
    body=$(cat)
    case "$body" in *'"sha":"1111111111111111111111111111111111111111"'*) ;; *) exit 1 ;; esac
    echo '{"status":"pending","details":{"uuid":"u-1"}}' ;;
  "api repos/o/r/pulls/7/merge-async/u-1")
    test "$GH_TOKEN" = bot-example
    echo '{"status":"merged"}' ;;
  *)
    test "$GH_TOKEN" = bot-example
    echo '{}' ;;
esac
"#,
        );
        let run = async |gh: &GhCli| {
            merge::approve_and_merge(
                gh,
                &MergeRequest::new("o/r", 7, HEAD).unwrap(),
                "2222222222222222222222222222222222222222",
                None,
                None,
                tokio::time::Instant::now() + Duration::from_secs(5),
                Duration::ZERO,
            )
            .await
        };
        assert_eq!(run(&gh).await.unwrap(), Merge::Merged);
        exec::write(&gh, "POST", "repos/o/r/merges", &[])
            .await
            .unwrap();
        exec::write(&gh, "POST", "repos/o/r/issues/7/comments", &[])
            .await
            .unwrap();
        assert_eq!(gh.git_read_token(), Some("bot-example"));
        assert_eq!(gh.git_write_token().unwrap(), Some("bot-example"));
        gh.merge_token_file = None;
        assert!(
            run(&gh)
                .await
                .unwrap_err()
                .to_string()
                .contains("merge needs the")
        );
        assert!(exec::get(&gh, "user").await.is_ok());
    }

    #[tokio::test]
    async fn controller_diagnostics_stay_private_and_bounded() {
        use crate::exec::Gh;
        let request = MergeRequest::new("o/r", 7, HEAD).unwrap();
        for script in [
            r#"cat >/dev/null; echo "$GH_TOKEN" >&2; exit 1"#,
            r#"cat >/dev/null; dd if=/dev/zero bs=1024 count=65 2>/dev/null"#,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let gh = fixture(dir.path(), script);
            let error = gh
                .landing_write(&request, LandingWrite::Merge)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(error, "could not complete the controller merge request");
        }
    }

    #[test]
    fn only_a_private_regular_file_is_a_merge_credential() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("credential");
        let link = dir.path().join("link");
        let configured = file.to_str();
        let refused = |path| {
            let error = read_token(path).unwrap_err().to_string();
            assert!(error.contains("merge needs the"));
            assert!(!error.contains("sample-credential"));
            assert!(!error.contains(dir.path().to_str().unwrap()));
        };
        refused(None);
        refused(configured);
        refused(Some("relative-file"));
        refused(dir.path().to_str());
        fs::write(&file, "sample-credential\n").unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
        refused(configured);
        fs::set_permissions(&file, Permissions::from_mode(0o600)).unwrap();
        symlink(&file, &link).unwrap();
        refused(link.to_str());
        assert_eq!(read_token(configured).unwrap(), "sample-credential");
        for value in [
            "".into(),
            "sample-credential\nextra".into(),
            "x".repeat(4097),
        ] {
            fs::write(&file, value).unwrap();
            refused(configured);
        }
    }

    #[test]
    fn merge_target_requires_one_repository_pr_and_exact_head() {
        let head = "a".repeat(40);
        for repo in ["", "../r", "o/../r", "o/r?q=x", "o/r/extra", "o/r\n"] {
            assert!(MergeRequest::new(repo, 7, &head).is_err());
        }
        assert!(MergeRequest::new("o/r", 0, &head).is_err());
        assert!(MergeRequest::new("o/r", 7, "main").is_err());
    }
}
