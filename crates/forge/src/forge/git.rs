//! Isolated bare-Git workspace and authenticated Git command helpers owned by the
//! forge group (`docs/design.md` §13, hgl-ai#949).
//!
//! Every operation runs with ambient Git config and hooks disabled so host-level URL
//! rewrites or user credentials never leak between remotes.

use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use hgl_ai_config::CommitIdentity;
use tokio::io::AsyncWriteExt;

use crate::{Error, Result, invalid};

const GIT_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) enum PushStatus {
    Pushed,
    Rejected,
}

// Require Git's complete, single-ref porcelain report for this exact update.
// In particular a remote failure (no status received) is ambiguous.
fn rejected(stdout: &[u8], refspec: &str) -> bool {
    let Ok(text) = std::str::from_utf8(stdout) else {
        return false;
    };
    let mut lines = text.lines();
    let (Some(to), Some(status), Some("Done"), None) =
        (lines.next(), lines.next(), lines.next(), lines.next())
    else {
        return false;
    };
    to.starts_with("To ")
        && status
            .strip_prefix(&format!("!\t{refspec}\t"))
            .is_some_and(|s| s.starts_with("[remote rejected] (") || s.starts_with("[rejected] ("))
}

#[cfg(test)]
#[test]
fn only_an_explicit_rejection_for_the_requested_ref_excludes_a_push() {
    let spec = "abc:refs/heads/main";
    let report = |status: &str| format!("To origin\n!\t{spec}\t{status} (reason)\nDone\n");
    for status in ["[rejected]", "[remote rejected]"] {
        let text = report(status);
        assert!(rejected(text.as_bytes(), spec));
        assert!(!rejected(text.as_bytes(), "def:refs/heads/main"));
        assert!(!rejected(text.trim_end_matches("Done\n").as_bytes(), spec));
    }
    assert!(!rejected(report("[remote failure]").as_bytes(), spec));
    assert!(!rejected(b"", spec));
}

/// Provider-owned Git HTTP authentication. Credentials are passed only via scoped
/// `GIT_CONFIG_*` environment variables, never in command arguments or error text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitAuth {
    None,
    /// Value for the HTTP `Authorization` header (for example `Basic ...` or `token ...`).
    HttpAuthHeader(String),
}

/// Configured Git remote endpoint returned by a forge provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitEndpoint {
    pub url: String,
    pub auth: GitAuth,
}

impl GitEndpoint {
    pub fn unauthenticated(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            auth: GitAuth::None,
        }
    }
}

/// Isolated bare Git workspace used for forge landings and release-back Git operations.
pub struct GitWorkspace {
    dir: tempfile::TempDir,
    disable_authenticated_redirects: bool,
}

impl GitWorkspace {
    /// Create and initialize a fresh bare repository inside `$TMPDIR`.
    pub async fn new() -> Result<Self> {
        let dir =
            tempfile::tempdir().map_err(|_| invalid("cannot create temporary Git workspace"))?;
        let ws = Self {
            dir,
            disable_authenticated_redirects: false,
        };
        ws.run_checked(&["init", "--bare", "--quiet", "--template="], None, None)
            .await?;
        Ok(ws)
    }

    /// The primary must stay at the checked repository, even on the same origin.
    /// The unauthenticated staging mirror retains normal Git transport behavior.
    pub(super) async fn for_landing() -> Result<Self> {
        let mut ws = Self::new().await?;
        ws.disable_authenticated_redirects = true;
        Ok(ws)
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Resolve a rev to a 40-character lowercase commit SHA.
    pub async fn resolve_commit(&self, rev: &str) -> Result<String> {
        let out = self
            .run_checked(
                &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
                None,
                None,
            )
            .await?;
        let sha = out.trim().to_string();
        hgl_ai_proto::check_head(&sha)?;
        Ok(sha)
    }

    /// Return whether `rev` exists as a commit object in this workspace.
    pub async fn commit_exists(&self, rev: &str) -> Result<bool> {
        let status = self
            .run_raw(
                &["cat-file", "-e", &format!("{rev}^{{commit}}")],
                None,
                None,
            )
            .await?;
        Ok(status.status.success())
    }

    /// Return the tree SHA of `commit`.
    pub async fn tree_of(&self, commit: &str) -> Result<String> {
        let out = self
            .run_checked(
                &["rev-parse", "--verify", &format!("{commit}^{{tree}}")],
                None,
                None,
            )
            .await?;
        let sha = out.trim().to_string();
        hgl_ai_proto::check_head(&sha)?;
        Ok(sha)
    }

    /// Return the ordered parent commit SHAs of `commit`.
    pub async fn parents_of(&self, commit: &str) -> Result<Vec<String>> {
        let out = self
            .run_checked(&["rev-list", "--parents", "-n", "1", commit], None, None)
            .await?;
        let mut parts = out.split_whitespace();
        let Some(self_sha) = parts.next() else {
            return Err(invalid("git rev-list returned empty parent list"));
        };
        hgl_ai_proto::check_head(self_sha)?;
        let mut parents = Vec::new();
        for p in parts {
            hgl_ai_proto::check_head(p)?;
            parents.push(p.to_string());
        }
        Ok(parents)
    }

    /// Return true iff `ancestor` exists in the workspace and is an ancestor of `descendant`.
    pub async fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        if !self.commit_exists(ancestor).await? || !self.commit_exists(descendant).await? {
            return Ok(false);
        }
        let out = self
            .run_raw(
                &["merge-base", "--is-ancestor", ancestor, descendant],
                None,
                None,
            )
            .await?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(invalid("git merge-base --is-ancestor failed")),
        }
    }

    /// Create a commit directly from `tree` and `parents` with `message` and `identity` (FORGE-6).
    pub async fn commit_tree(
        &self,
        tree: &str,
        parents: &[&str],
        message: &str,
        identity: &CommitIdentity,
        timestamp: DateTime<Utc>,
    ) -> Result<String> {
        identity.validate("release identity").map_err(invalid)?;
        hgl_ai_proto::check_head(tree)?;
        let mut args = vec!["commit-tree", tree];
        for p in parents {
            hgl_ai_proto::check_head(p)?;
            args.push("-p");
            args.push(p);
        }
        let stamp = timestamp.to_rfc3339_opts(SecondsFormat::Secs, true);
        let out = self
            .run_commit_tree(&args, message, identity, &stamp)
            .await?;
        let sha = out.trim().to_string();
        hgl_ai_proto::check_head(&sha)?;
        Ok(sha)
    }

    /// Fetch `remote_ref` with its whole history into `local_ref` (a merge needs the merge
    /// base, so never shallow): the commit fetched, or `Ok(None)` when the ref is absent.
    pub async fn fetch_ref_history(
        &self,
        endpoint: &GitEndpoint,
        remote_ref: &str,
        local_ref: &str,
    ) -> Result<Option<String>> {
        if self.remote_ref(endpoint, remote_ref).await?.is_none() {
            return Ok(None);
        }
        let refspec = format!("+{remote_ref}:{local_ref}");
        self.run_checked(
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--",
                &endpoint.url,
                &refspec,
            ],
            Some(endpoint),
            None,
        )
        .await?;
        self.resolve_commit(local_ref).await.map(Some)
    }

    /// The tree of merging `theirs` into `ours` (Git's `merge-tree --write-tree`), or
    /// `Ok(None)` when the two conflict.
    pub async fn merge_tree(&self, ours: &str, theirs: &str) -> Result<Option<String>> {
        hgl_ai_proto::check_head(ours)?;
        hgl_ai_proto::check_head(theirs)?;
        let out = self
            .run_raw(
                &["merge-tree", "--write-tree", "--no-messages", ours, theirs],
                None,
                None,
            )
            .await?;
        match out.status.code() {
            Some(0) => {
                let text = String::from_utf8(out.stdout)
                    .map_err(|_| invalid("git merge-tree produced non-UTF-8"))?;
                let tree = text.lines().next().unwrap_or_default().trim().to_owned();
                hgl_ai_proto::check_head(&tree)?;
                Ok(Some(tree))
            }
            Some(1) => Ok(None),
            _ => Err(invalid("git merge-tree failed")),
        }
    }

    /// Conditionally push `commit` to `target_ref` on `endpoint` using `--force-with-lease`.
    pub async fn push_ref(
        &self,
        endpoint: &GitEndpoint,
        commit: &str,
        target_ref: &str,
        expected_old: Option<&str>,
    ) -> Result<()> {
        match self
            .push_ref_status(endpoint, commit, target_ref, expected_old)
            .await?
        {
            PushStatus::Pushed => Ok(()),
            PushStatus::Rejected => Err(invalid("git push failed")),
        }
    }

    pub(super) async fn push_ref_status(
        &self,
        endpoint: &GitEndpoint,
        commit: &str,
        target_ref: &str,
        expected_old: Option<&str>,
    ) -> Result<PushStatus> {
        hgl_ai_proto::check_head(commit)?;
        let refspec = format!("{commit}:{target_ref}");
        let mut args = vec!["push", "--quiet", "--porcelain"];
        let lease;
        if let Some(old) = expected_old {
            if !old.is_empty() {
                hgl_ai_proto::check_head(old)?;
            }
            lease = format!("--force-with-lease={target_ref}:{old}");
            args.push(&lease);
        }
        args.push("--");
        args.push(&endpoint.url);
        args.push(&refspec);
        let mut cmd = self.base_command(Some(endpoint))?;
        cmd.env("LC_ALL", "C").args(args);
        let out = exec_with_timeout(cmd, None, "push").await?;
        if out.status.success() {
            Ok(PushStatus::Pushed)
        } else if out.status.code() == Some(1) && rejected(&out.stdout, &refspec) {
            Ok(PushStatus::Rejected)
        } else {
            Err(invalid("git push failed"))
        }
    }

    /// Read `full_ref` (for example `refs/heads/main`) on `endpoint` without fetching.
    pub async fn remote_ref(
        &self,
        endpoint: &GitEndpoint,
        full_ref: &str,
    ) -> Result<Option<String>> {
        let ls = self
            .run_checked(
                &["ls-remote", "--", &endpoint.url, full_ref],
                Some(endpoint),
                None,
            )
            .await?;
        parse_ls_remote_head(&ls, full_ref)
    }

    /// Every ref on `endpoint` matching `pattern` (an `ls-remote` pattern such as
    /// `refs/heads/release/candidate-*`), as `(ref, sha)`.
    pub async fn remote_refs(
        &self,
        endpoint: &GitEndpoint,
        pattern: &str,
    ) -> Result<Vec<(String, String)>> {
        let ls = self
            .run_checked(
                &["ls-remote", "--", &endpoint.url, pattern],
                Some(endpoint),
                None,
            )
            .await?;
        let mut out = Vec::new();
        for line in ls.lines() {
            let Some((sha, name)) = line.trim().split_once('\t') else {
                continue;
            };
            hgl_ai_proto::check_head(sha.trim())?;
            out.push((name.trim().to_string(), sha.trim().to_string()));
        }
        Ok(out)
    }

    /// Delete `target_ref` on `endpoint` if it still names `expected_old`.
    pub async fn delete_ref(
        &self,
        endpoint: &GitEndpoint,
        target_ref: &str,
        expected_old: &str,
    ) -> Result<()> {
        hgl_ai_proto::check_head(expected_old)?;
        let lease = format!("--force-with-lease={target_ref}:{expected_old}");
        let refspec = format!(":{target_ref}");
        self.run_checked(
            &["push", "--quiet", &lease, "--", &endpoint.url, &refspec],
            Some(endpoint),
            None,
        )
        .await?;
        Ok(())
    }

    /// Commits reachable from `head` and not from `base`, as `(sha, message)`.
    pub async fn commit_messages(&self, base: &str, head: &str) -> Result<Vec<(String, String)>> {
        hgl_ai_proto::check_head(base)?;
        hgl_ai_proto::check_head(head)?;
        let range = format!("{base}..{head}");
        let raw = self
            .run_checked(
                &["log", "--topo-order", "-z", "--format=%H%n%B", &range],
                None,
                None,
            )
            .await?;
        let mut out = Vec::new();
        for record in raw.split('\0') {
            if record.is_empty() {
                continue;
            }
            let (sha, msg) = record
                .split_once('\n')
                .ok_or_else(|| invalid("malformed git log commit record"))?;
            hgl_ai_proto::check_head(sha)?;
            out.push((sha.to_owned(), msg.trim_end_matches('\n').to_owned()));
        }
        Ok(out)
    }

    pub async fn run_checked(
        &self,
        args: &[&str],
        endpoint: Option<&GitEndpoint>,
        stdin: Option<&[u8]>,
    ) -> Result<String> {
        let out = self.run_raw(args, endpoint, stdin).await?;
        if !out.status.success() {
            return Err(invalid(format!(
                "git {} failed",
                args.first().copied().unwrap_or("command")
            )));
        }
        String::from_utf8(out.stdout).map_err(|_| invalid("git produced non-UTF-8 output"))
    }

    pub async fn run_raw(
        &self,
        args: &[&str],
        endpoint: Option<&GitEndpoint>,
        stdin: Option<&[u8]>,
    ) -> Result<Output> {
        let mut cmd = self.base_command(endpoint)?;
        cmd.args(args);
        exec_with_timeout(cmd, stdin, args.first().copied().unwrap_or("command")).await
    }

    pub(crate) async fn run_commit_tree(
        &self,
        args: &[&str],
        message: &str,
        identity: &CommitIdentity,
        stamp: &str,
    ) -> Result<String> {
        let mut cmd = self.base_command(None)?;
        cmd.env("GIT_AUTHOR_NAME", &identity.name)
            .env("GIT_AUTHOR_EMAIL", &identity.email)
            .env("GIT_COMMITTER_NAME", &identity.name)
            .env("GIT_COMMITTER_EMAIL", &identity.email)
            .env("GIT_AUTHOR_DATE", stamp)
            .env("GIT_COMMITTER_DATE", stamp)
            .args(args);
        let out = exec_with_timeout(cmd, Some(message.as_bytes()), "commit-tree").await?;
        if !out.status.success() {
            return Err(invalid("git commit-tree failed"));
        }
        String::from_utf8(out.stdout).map_err(|_| invalid("git commit-tree produced non-UTF-8"))
    }

    pub(crate) fn base_command(
        &self,
        endpoint: Option<&GitEndpoint>,
    ) -> Result<tokio::process::Command> {
        let mut cmd = tokio::process::Command::new("git");
        cmd.current_dir(self.dir.path())
            .arg("--git-dir=.")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.attributesFile=/dev/null",
                "-c",
                "credential.helper=",
                "-c",
                "commit.gpgSign=false",
                // With it `--topo-order` walks a range right whatever the dates (#6227).
                "-c",
                "fetch.writeCommitGraph=true",
            ])
            .env_remove("GIT_DIR")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_GRAFT_FILE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_SHALLOW_FILE")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_ATTR_SOURCE")
            .env_remove("GIT_ASKPASS")
            .env_remove("SSH_ASKPASS")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                self.dir.path().join("unused-global-config"),
            )
            .env("GIT_ATTR_NOSYSTEM", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(ep) = endpoint
            && let GitAuth::HttpAuthHeader(header) = &ep.auth
            && let Some(origin) = http_origin(&ep.url)?
        {
            if self.disable_authenticated_redirects {
                cmd.args(["-c", "http.followRedirects=false"]);
            }
            cmd.env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", format!("http.{origin}/.extraHeader"))
                .env("GIT_CONFIG_VALUE_0", format!("Authorization: {header}"));
        }
        Ok(cmd)
    }
}

/// Drain output while writing input. Dropping the wait future on timeout
/// also drops the child, which is configured with kill_on_drop.
async fn communicate<T>(
    mut pipe: impl tokio::io::AsyncWrite + Unpin,
    input: &[u8],
    wait: impl Future<Output = std::io::Result<T>>,
    subcmd: &str,
) -> Result<T> {
    let write = async move {
        pipe.write_all(input)
            .await
            .map_err(|_| Error::Invalid(format!("writing stdin for git {subcmd} failed")))
    };
    let read = async {
        wait.await
            .map_err(|_| Error::Invalid(format!("git {subcmd} failed")))
    };
    tokio::time::timeout(GIT_TIMEOUT, async { tokio::try_join!(write, read) })
        .await
        .map_err(|_| Error::Invalid(format!("git {subcmd} timed out")))?
        .map(|((), output)| output)
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn stalled_patch_input_is_bounded_by_the_git_deadline() {
    let (pipe, _unread) = tokio::io::duplex(1);
    let err = communicate(pipe, b"patch", async { Ok(()) }, "patch-id")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("git patch-id timed out"));
}

/// Every workspace Git call awaits this. The boxed process future keeps its
/// ~4.6 KiB out of each caller, whose debug poll frame copies an awaited
/// future at every await (the landing chain runs on a 2 MiB test stack).
fn exec_with_timeout<'a>(
    cmd: tokio::process::Command,
    stdin: Option<&'a [u8]>,
    subcmd: &'a str,
) -> std::pin::Pin<Box<impl Future<Output = Result<Output>> + 'a>> {
    Box::pin(exec_unboxed(cmd, stdin, subcmd))
}

async fn exec_unboxed(
    mut cmd: tokio::process::Command,
    stdin: Option<&[u8]>,
    subcmd: &str,
) -> Result<Output> {
    if let Some(input) = stdin {
        cmd.stdin(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|_| Error::Invalid(format!("could not run git {subcmd}")))?;
        let pipe = child.stdin.take().expect("stdin configured as piped");
        communicate(pipe, input, child.wait_with_output(), subcmd).await
    } else {
        cmd.stdin(Stdio::null());
        tokio::time::timeout(GIT_TIMEOUT, cmd.output())
            .await
            .map_err(|_| Error::Invalid(format!("git {subcmd} timed out")))?
            .map_err(|_| Error::Invalid(format!("could not run git {subcmd}")))
    }
}

fn http_origin(url: &str) -> Result<Option<String>> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Ok(None);
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| invalid("invalid HTTP Git endpoint URL"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| invalid("Git endpoint URL has no host"))?;
    let origin = match parsed.port() {
        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
        None => format!("{}://{host}", parsed.scheme()),
    };
    Ok(Some(origin))
}

pub fn parse_ls_remote_head(output: &str, expected_ref: &str) -> Result<Option<String>> {
    let mut found = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((sha, reference)) = trimmed.split_once('\t') else {
            continue;
        };
        if reference.trim() == expected_ref {
            hgl_ai_proto::check_head(sha.trim())?;
            found = Some(sha.trim().to_string());
            break;
        }
    }
    Ok(found)
}

/// How a Git read authenticates to its remote (hgl-ai#1220).
#[derive(Clone, Copy)]
pub enum GitRead<'a> {
    /// A GitHub remote: `gh`'s credential helper, with this token if any.
    Github(Option<&'a str>),
    /// Another forge: this `Authorization` header value for the remote's origin, carried in
    /// the environment and never through `gh`.
    Header(&'a str),
}

pub fn is_github_https(url: &str) -> bool {
    url.strip_prefix(crate::exec::GITHUB_WEB_BASE)
        .is_some_and(|rest| rest.starts_with('/'))
}

pub fn configure_git_auth(
    cmd: &mut tokio::process::Command,
    remote_url: Option<&str>,
    use_gh_helper: bool,
    token: Option<&str>,
) {
    if let Some(token) = token {
        cmd.env_remove("GH_TOKEN")
            .env_remove("GH_ENTERPRISE_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GITHUB_ENTERPRISE_TOKEN");
        let is_public_github = remote_url
            .and_then(crate::exec::url_host)
            .is_none_or(|h| h.eq_ignore_ascii_case(crate::exec::GITHUB_HOST));
        if is_public_github {
            cmd.env("GH_TOKEN", token);
        } else {
            cmd.env("GH_ENTERPRISE_TOKEN", token);
        }
        cmd.args([
            "-c",
            "credential.helper=",
            "-c",
            "credential.helper=!gh auth git-credential",
        ]);
    } else if use_gh_helper {
        cmd.args([
            "-c",
            "credential.helper=",
            "-c",
            "credential.helper=!gh auth git-credential",
        ]);
    }
}

/// The configuration of a forge Git read (hgl-ai#1220): `Authorization: <header>` for the
/// HTTP remote's origin, as `GIT_CONFIG_*` environment (never in the arguments). Redirects
/// are not followed: Git would send the header on to any redirect target.
pub fn header_config(
    remote_url: Option<&str>,
    header: &str,
) -> Result<[(&'static str, String); 5]> {
    let origin = remote_url
        .and_then(crate::exec::origin_of)
        .ok_or_else(|| Error::Invalid("a forge Git read needs an HTTP remote".into()))?;
    Ok([
        ("GIT_CONFIG_COUNT", "2".into()),
        ("GIT_CONFIG_KEY_0", format!("http.{origin}/.extraHeader")),
        ("GIT_CONFIG_VALUE_0", format!("Authorization: {header}")),
        ("GIT_CONFIG_KEY_1", "http.followRedirects".into()),
        ("GIT_CONFIG_VALUE_1", "false".into()),
    ])
}

/// [`header_config`], with no credential helper asked and no GitHub token in reach.
fn configure_header_auth(
    cmd: &mut tokio::process::Command,
    remote_url: Option<&str>,
    header: &str,
) -> Result<()> {
    let config = header_config(remote_url, header)?;
    cmd.env_remove("GH_TOKEN")
        .env_remove("GH_ENTERPRISE_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GITHUB_ENTERPRISE_TOKEN")
        .args(["-c", "credential.helper="])
        .envs(config);
    Ok(())
}

pub async fn success(path: &Path, args: &[&str], source: Option<&str>) -> Result<()> {
    if run(path, args, source).await?.status.success() {
        Ok(())
    } else {
        Err(Error::Invalid(format!("git {} failed", args[0])))
    }
}

pub async fn success_authenticated(
    path: &Path,
    args: &[&str],
    source: Option<&str>,
    token: Option<&str>,
) -> Result<()> {
    if run_authenticated_for(path, None, args, source, token)
        .await?
        .status
        .success()
    {
        Ok(())
    } else {
        Err(Error::Invalid(format!("git {} failed", args[0])))
    }
}

pub async fn success_authenticated_for(
    path: &Path,
    remote_url: &str,
    args: &[&str],
    source: Option<&str>,
    token: Option<&str>,
) -> Result<()> {
    if run_authenticated_for(path, Some(remote_url), args, source, token)
        .await?
        .status
        .success()
    {
        Ok(())
    } else {
        Err(Error::Invalid(format!("git {} failed", args[0])))
    }
}

pub async fn run(path: &Path, args: &[&str], source: Option<&str>) -> Result<Output> {
    run_authenticated_for(path, None, args, source, None).await
}

pub async fn run_authenticated(
    path: &Path,
    args: &[&str],
    source: Option<&str>,
    token: Option<&str>,
) -> Result<Output> {
    run_authenticated_for(path, None, args, source, token).await
}

pub(crate) async fn run_authenticated_for(
    path: &Path,
    remote_url: Option<&str>,
    args: &[&str],
    source: Option<&str>,
    token: Option<&str>,
) -> Result<Output> {
    run_as(path, remote_url, args, source, GitRead::Github(token)).await
}

pub async fn run_as(
    path: &Path,
    remote_url: Option<&str>,
    args: &[&str],
    source: Option<&str>,
    auth: GitRead<'_>,
) -> Result<Output> {
    let mut cmd = isolated_command(path, remote_url, args, source, auth)?;
    // Boxed for the same reason as `exec_with_timeout`.
    Box::pin(tokio::time::timeout(GIT_TIMEOUT, cmd.output()))
        .await
        .map_err(|_| Error::Invalid(format!("git {} timed out", args[0])))?
        .map_err(|_| Error::Invalid(format!("could not run git {}", args[0])))
}

/// The whitespace-sensitive ID of a single diff, in the same isolated Git environment.
pub async fn patch_id(path: &Path, diff: &[u8]) -> Result<String> {
    let args = ["patch-id", "--verbatim"];
    let mut cmd = isolated_command(path, None, &args, None, GitRead::Github(None))?;
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    let out = exec_with_timeout(cmd, Some(diff), "patch-id").await?;
    let invalid_id = || invalid("git patch-id failed to identify a single patch");
    let text = std::str::from_utf8(&out.stdout).map_err(|_| invalid_id())?;
    let [id, commit] = text.split_whitespace().collect::<Vec<_>>()[..] else {
        return Err(invalid_id());
    };
    if !out.status.success() || commit != "0000000000000000000000000000000000000000" {
        return Err(invalid_id());
    }
    hgl_ai_proto::check_head(id).map_err(|_| invalid_id())?;
    Ok(id.to_owned())
}

fn isolated_command(
    path: &Path,
    remote_url: Option<&str>,
    args: &[&str],
    source: Option<&str>,
    auth: GitRead<'_>,
) -> Result<tokio::process::Command> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.current_dir(path)
        .arg("--git-dir=.")
        // A fetch inherits the host's configuration. With `false` there Git writes no
        // commit graph, and says so only in a warning (#6227).
        .args(["-c", "core.commitGraph=true"])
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
    let inferred_url = remote_url.or_else(|| {
        args.iter()
            .copied()
            .find(|arg| arg.starts_with("https://") || arg.starts_with("http://"))
    });
    let github_remote = matches!(args.first().copied(), Some("fetch" | "ls-remote"))
        && args.iter().any(|arg| is_github_https(arg));
    match auth {
        GitRead::Github(token) => configure_git_auth(&mut cmd, inferred_url, github_remote, token),
        GitRead::Header(header) => configure_header_auth(&mut cmd, inferred_url, header)?,
    }
    if args[0] != "fetch" && args[0] != "ls-remote" {
        cmd.args(["-c", "core.attributesFile=/dev/null"])
            .env_remove("GIT_DIFF_OPTS")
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
    if args[0] == "commit-tree" {
        cmd.env("GIT_AUTHOR_NAME", "hgl-ai")
            .env("GIT_AUTHOR_EMAIL", "train@example.invalid")
            .env("GIT_COMMITTER_NAME", "hgl-ai")
            .env("GIT_COMMITTER_EMAIL", "train@example.invalid")
            .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z");
    }
    cmd.args(args);
    Ok(cmd)
}
