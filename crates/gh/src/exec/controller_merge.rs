//! The only requests that carry the controller's GitHub credential.
use std::io::Read as _;
use std::os::unix::fs::MetadataExt;
use std::process::Stdio;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{GhCli, Output};
use crate::{Error, Result};

/// Constructed at the gate from an exact head. Callers cannot supply an endpoint,
/// command-line options or an arbitrary request body.
pub struct MergeRequest {
    pub(crate) pull: String,
    pub(crate) hostname: String,
    pub(crate) credential_file: Option<String>,
    #[cfg(test)]
    pub(crate) full: String,
    #[cfg(test)]
    pub(crate) number: u64,
    #[cfg(all(test, feature = "integration-tests"))]
    pub(crate) owner: String,
    pub(crate) head: String,
}

#[derive(Clone, Copy)]
pub enum LandingWrite {
    Approve,
    Merge,
    Dismiss(u64),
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
            #[cfg(test)]
            number,
            #[cfg(test)]
            full: full.to_owned(),
            #[cfg(all(test, feature = "integration-tests"))]
            owner: owner.to_owned(),
            pull: format!("repos/{full}/pulls/{number}"),
            hostname: super::GITHUB_HOST.to_owned(),
            credential_file: None,
            head: head.to_owned(),
        })
    }

    /// Construct a landing write request bound to a resolved working repository and private
    /// role credential (`#847` contract).
    pub(crate) fn with_resolved(
        resolved: &crate::forge::ResolvedRepo,
        number: u64,
        head: &str,
        credential: &crate::forge::RoleCredential,
    ) -> Result<Self> {
        let full = resolved.full_name();
        let mut req = Self::new(&full, number, head)?;
        let api_base = resolved.api_base.trim_end_matches('/');
        if !resolved.is_default_github_api() {
            let host = super::cli_hostname(api_base)
                .ok_or_else(|| crate::invalid("invalid resolved forge api_base"))?;
            req.hostname = host.to_owned();
            req.pull = format!("{api_base}/repos/{full}/pulls/{number}");
        }
        req.credential_file = credential
            .landing_token_file
            .as_ref()
            .map(|p| p.display().to_string());
        Ok(req)
    }

    pub(crate) fn args(&self, write: LandingWrite) -> Vec<String> {
        match write {
            LandingWrite::Approve => super::json_args("POST", &format!("{}/reviews", self.pull)),
            LandingWrite::Dismiss(id) => {
                super::json_args("PUT", &format!("{}/reviews/{id}/dismissals", self.pull))
            }
            LandingWrite::Merge => super::json_args("PUT", &format!("{}/merge-async", self.pull)),
        }
    }

    pub(crate) fn body(&self, write: LandingWrite) -> Vec<u8> {
        match write {
            LandingWrite::Approve => serde_json::json!({"event":"APPROVE", "commit_id": self.head, "body": crate::forge::github::APPROVAL_BODY}),
            LandingWrite::Dismiss(_) => serde_json::json!({"message":"Gated head changed before landing."}),
            LandingWrite::Merge => crate::forge::github::merge_body(&self.head),
        }
        .to_string()
        .into_bytes()
    }
}

fn credential_error() -> Error {
    Error::Auth(
        "merge needs the merge token (see docs/install-profiles.md#auto-land-owner-setup)".into(),
    )
}

fn read_token(configured: Option<&str>) -> Result<String> {
    let path = hgl_ai_config::expand(configured.ok_or_else(credential_error)?)
        .map_err(|_| credential_error())?;
    if !path.is_absolute() {
        return Err(credential_error());
    }
    let root = std::fs::File::open("/").map_err(|_| credential_error())?;
    read_beneath(
        root,
        path.strip_prefix("/").map_err(|_| credential_error())?,
    )
}

/// Walk from a trusted directory descriptor, checking each component before using it.
fn read_beneath(mut dir: std::fs::File, relative: &std::path::Path) -> Result<String> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    // SAFETY: geteuid only reads the process's effective user ID.
    let uid = unsafe { libc::geteuid() };
    let mut components = relative.components().peekable();
    let file = loop {
        let meta = dir.metadata().map_err(|_| credential_error())?;
        if !meta.is_dir() || (meta.uid() != uid && meta.uid() != 0) || meta.mode() & 0o022 != 0 {
            return Err(credential_error());
        }
        let Some(std::path::Component::Normal(name)) = components.next() else {
            return Err(credential_error());
        };
        let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| credential_error())?;
        let last = components.peek().is_none();
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | if last { 0 } else { libc::O_DIRECTORY };
        // SAFETY: dir and the nul-terminated component live throughout openat.
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(credential_error());
        }
        // SAFETY: openat returned a new owned file descriptor.
        let next = unsafe { std::fs::File::from_raw_fd(fd) };
        if last {
            break next;
        }
        dir = next;
    };
    let metadata = file.metadata().map_err(|_| credential_error())?;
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
    let token = read_token(
        request
            .credential_file
            .as_deref()
            .or(gh.merge_token_file.as_deref()),
    )?;
    send(gh, request, write, &token).await
}

#[cfg(test)]
pub(crate) async fn submit_under(
    gh: &GhCli,
    root: &std::path::Path,
    request: &MergeRequest,
    write: LandingWrite,
) -> Result<Output> {
    let path = request
        .credential_file
        .as_deref()
        .or(gh.merge_token_file.as_deref())
        .ok_or_else(credential_error)?;
    let rel = std::path::Path::new(path)
        .strip_prefix(root)
        .map_err(|_| credential_error())?;
    let token = read_beneath(
        std::fs::File::open(root).map_err(|_| credential_error())?,
        rel,
    )?;
    send(gh, request, write, &token).await
}

async fn send(
    gh: &GhCli,
    request: &MergeRequest,
    write: LandingWrite,
    token: &str,
) -> Result<Output> {
    let out = send_inner(gh, request, write, token).await;
    // The controller's own credential has its own allowance: counted, never skipped.
    crate::meter::record(
        &request.args(write),
        match &out {
            Ok(o) if o.ok => crate::meter::Outcome::Ok,
            _ => crate::meter::Outcome::Failed,
        },
    );
    out
}

async fn send_inner(
    gh: &GhCli,
    request: &MergeRequest,
    write: LandingWrite,
    token: &str,
) -> Result<Output> {
    let failed = || crate::invalid("could not complete the controller merge request");
    let mut cmd = tokio::process::Command::from(
        hgl_ai_usage::unattended::command(&gh.program).map_err(|_| failed())?,
    );
    cmd.args(request.args(write))
        .args(["--hostname", &request.hostname])
        .env_clear()
        .envs(hgl_ai_usage::unattended::ENV.iter().copied())
        .current_dir("/")
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("GH_CONFIG_DIR", "/etc/hgl-ai/gh-empty")
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if request.hostname.eq_ignore_ascii_case(super::GITHUB_HOST) {
        cmd.env("GH_TOKEN", token);
    } else {
        cmd.env("GH_ENTERPRISE_TOKEN", token);
    }
    let mut child = cmd.spawn().map_err(|_| failed())?;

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
    if stdout.contains(token) || stderr.contains(token) {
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
        fs::set_permissions(dir, Permissions::from_mode(0o700)).unwrap();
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

    // Test directories may be below a shared tmp directory. Anchor the fixture
    // at its private directory; the production reader always anchors at /.
    struct Fixture<'a>(&'a GhCli, &'a std::path::Path);

    impl super::super::Gh for Fixture<'_> {
        async fn exec(&self, args: Vec<String>, input: Option<Vec<u8>>) -> Result<Output> {
            self.0.exec(args, input).await
        }
        async fn landing_write(&self, req: &MergeRequest, write: LandingWrite) -> Result<Output> {
            let path = self
                .0
                .merge_token_file
                .as_ref()
                .ok_or_else(credential_error)?;
            let rel = std::path::Path::new(path).strip_prefix(self.1).unwrap();
            let token = read_beneath(std::fs::File::open(self.1).unwrap(), rel)?;
            send(self.0, req, write, &token).await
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
  "api --method GET --hostname github.com --include -- repos/o/r/pulls?state=open&per_page=100" | \
  "api --method GET --hostname github.com --include -- repos/o/r/pulls/7/reviews?per_page=100")
    test "$GH_TOKEN" = bot-example
    echo '[]' ;;
  "api --include --method GET --hostname github.com -- repos/o/r/pulls/7")
    test "$GH_TOKEN" = bot-example
    echo '{"number":7,"state":"open","draft":false,"base":{"ref":"main","sha":"2222222222222222222222222222222222222222"},"head":{"sha":"1111111111111111111111111111111111111111"}}' ;;
  "api --include --method GET --hostname github.com -- repos/o/r/git/ref/heads/main")
    test "$GH_TOKEN" = bot-example
    echo '{"object":{"sha":"2222222222222222222222222222222222222222"}}' ;;
  "api -X POST repos/o/r/pulls/7/reviews --input - --hostname github.com")
    test "$GH_TOKEN" = controller-example
    test "$PWD" = / && test "$GH_CONFIG_DIR" = /etc/hgl-ai/gh-empty && test -z "${HTTPS_PROXY-}${SSL_CERT_FILE-}"
    body=$(cat)
    case "$body" in *'"commit_id":"1111111111111111111111111111111111111111"'*'"event":"APPROVE"'*) ;; *) exit 1 ;; esac
    echo '{"id":12,"user":{"login":"o"},"state":"APPROVED","commit_id":"1111111111111111111111111111111111111111"}' ;;
  "api -X PUT repos/o/r/pulls/7/merge-async --input - --hostname github.com")
    test "$GH_TOKEN" = controller-example
    test "$PWD" = / && test "$GH_CONFIG_DIR" = /etc/hgl-ai/gh-empty && test -z "${HTTPS_PROXY-}${SSL_CERT_FILE-}"
    body=$(cat)
    case "$body" in *'"sha":"1111111111111111111111111111111111111111"'*) ;; *) exit 1 ;; esac
    echo '{"status":"pending","details":{"uuid":"u-1"}}' ;;
  "api --hostname github.com --include repos/o/r/pulls/7/merge-async/u-1")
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
                &Fixture(gh, dir.path()),
                &MergeRequest::new("o/r", 7, HEAD).unwrap(),
                "2222222222222222222222222222222222222222",
                None,
                None,
                tokio::time::Instant::now() + Duration::from_secs(5),
                Duration::ZERO,
            )
            .await
        };
        assert_eq!(
            run(&gh).await.unwrap(),
            Merge::Merged {
                uuid: Some("u-1".into())
            }
        );
        exec::write(&gh, "POST", "repos/o/r/merges", &[])
            .await
            .unwrap();
        exec::write(&gh, "POST", "repos/o/r/issues/7/comments", &[])
            .await
            .unwrap();
        assert_eq!(gh.git_read_token(), Some("bot-example"));
        assert_eq!(gh.git_write_token().unwrap(), Some("bot-example"));
        gh.merge_token_file = None;
        assert!(run(&gh).await.unwrap_err().to_string().contains(
            "merge needs the merge token (see docs/install-profiles.md#auto-land-owner-setup)"
        ));
        assert!(exec::get(&gh, "user").await.is_ok());
        // The controller's own transport is counted too (review of #757, P2).
        let call = "PUT repos/:o/:r/pulls/:n/merge-async";
        assert!(crate::meter::total(call, crate::meter::Outcome::Ok) >= 1);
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
            let error = Fixture(&gh, dir.path())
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
        fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
        let file = dir.path().join("credential");
        let link = dir.path().join("link");
        let read = |name: &str| {
            read_beneath(
                fs::File::open(dir.path()).unwrap(),
                std::path::Path::new(name),
            )
        };
        assert!(read_token(None).is_err());
        assert!(read_token(Some("relative")).is_err());
        assert!(read("credential").is_err());
        fs::write(&file, "sample-credential\n").unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
        assert!(read("credential").is_err());
        fs::set_permissions(&file, Permissions::from_mode(0o600)).unwrap();
        symlink(&file, &link).unwrap();
        assert!(read("link").is_err());
        assert_eq!(read("credential").unwrap(), "sample-credential");
        for value in [
            "".into(),
            "sample-credential\nextra".into(),
            "x".repeat(4097),
        ] {
            fs::write(&file, value).unwrap();
            assert!(read("credential").is_err());
        }
        let parent = dir.path().join("parent");
        fs::create_dir(&parent).unwrap();
        fs::write(&file, "sample-credential").unwrap();
        fs::rename(&file, parent.join("credential")).unwrap();
        symlink(&parent, dir.path().join("alias")).unwrap();
        assert!(read("alias/credential").is_err());
        fs::set_permissions(&parent, Permissions::from_mode(0o770)).unwrap();
        assert!(read("parent/credential").is_err());
        fs::set_permissions(&parent, Permissions::from_mode(0o700)).unwrap();
        assert_eq!(read("parent/credential").unwrap(), "sample-credential");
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
