//! Build integration commits in a disposable bare Git repository.
use std::collections::BTreeSet;

use crate::train::history::{run, success, success_authenticated};
use crate::{Result, invalid};

use super::Member;

pub(super) struct Git(tempfile::TempDir);

pub(super) struct Changes {
    pub paths: BTreeSet<Vec<u8>>,
    pub lines: u64,
}

impl Git {
    pub async fn fetch(
        url: &str,
        main: &str,
        members: &[Member],
        token: Option<&str>,
    ) -> Result<Self> {
        let dir = tempfile::tempdir().map_err(|_| invalid("could not create batch Git scratch"))?;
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
        let mut args = vec![
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-auto-gc",
            "--",
            url,
            main,
        ];
        args.extend(members.iter().map(|m| m.head.as_str()));
        success_authenticated(path, &args, None, token).await?;
        Ok(Self(dir))
    }

    pub async fn integrate(
        &self,
        batch: u64,
        main: &str,
        members: &[Member],
    ) -> Result<(String, Vec<Member>)> {
        let mut candidates: Vec<&Member> = Vec::new();
        for member in members {
            if self.ancestor(&member.head, main).await? {
                continue;
            }
            // Check all requested heads before merging. A skipped conflict can
            // still be an ancestor of a later candidate.
            for previous in &candidates {
                if self.ancestor(&previous.head, &member.head).await?
                    || self.ancestor(&member.head, &previous.head).await?
                {
                    return Err(invalid("a batch member contains another member's head"));
                }
            }
            candidates.push(member);
        }
        let path = self.0.path();
        let mut tip = main.to_string();
        let mut included = Vec::new();
        let mut lines = 0u64;
        for member in candidates {
            let merged = run(
                path,
                &[
                    "merge-tree",
                    "--write-tree",
                    "--no-messages",
                    &tip,
                    &member.head,
                ],
                Some(&tip),
            )
            .await?;
            let tree = match merged.status.code() {
                Some(0) => sha(&merged.stdout)?,
                Some(1) => continue,
                _ => return Err(invalid("could not merge batch member")),
            };
            lines = lines.saturating_add(self.member_changes(main, member).await?.lines);
            if lines > 1_500 {
                return Err(invalid("batch exceeds 1,500 changed lines"));
            }
            let message = format!("Batch {batch}: merge #{}", member.pr);
            let commit = run(
                path,
                &[
                    "commit-tree",
                    &tree,
                    "-p",
                    &tip,
                    "-p",
                    &member.head,
                    "-m",
                    &message,
                ],
                None,
            )
            .await?;
            if !commit.status.success() {
                return Err(invalid("could not create batch merge commit"));
            }
            tip = sha(&commit.stdout)?;
            included.push(member.clone());
        }
        Ok((tip, included))
    }

    pub async fn member_changes(&self, main: &str, member: &Member) -> Result<Changes> {
        let bases = run(
            self.0.path(),
            &["merge-base", "--all", main, &member.head],
            None,
        )
        .await?;
        if !bases.status.success() {
            return Err(invalid("could not find a batch member's merge base"));
        }
        let base = sha(&bases.stdout)?;
        self.changes(&base, &member.head).await
    }

    pub async fn changes(&self, from: &str, to: &str) -> Result<Changes> {
        let args = [
            "diff",
            "--numstat",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "-z",
            from,
            to,
            "--",
        ];
        let out = run(self.0.path(), &args, None).await?;
        if !out.status.success() {
            return Err(invalid("could not read batch changes"));
        }
        let mut paths = BTreeSet::new();
        let mut lines = 0u64;
        let records = out.stdout.split_inclusive(|b| *b == 0);
        for record in records {
            let record = record.strip_suffix(&[0]).ok_or_else(invalid_stat)?;
            let mut fields = record.splitn(3, |b| *b == b'\t');
            for _ in 0..2 {
                let field = fields.next().ok_or_else(invalid_stat)?;
                if field != b"-" {
                    let count = std::str::from_utf8(field)
                        .ok()
                        .and_then(|n| n.parse::<u64>().ok())
                        .ok_or_else(invalid_stat)?;
                    lines = lines.saturating_add(count);
                }
            }
            paths.insert(
                fields
                    .next()
                    .filter(|p| !p.is_empty())
                    .ok_or_else(invalid_stat)?
                    .into(),
            );
        }
        Ok(Changes { paths, lines })
    }

    async fn ancestor(&self, ancestor: &str, head: &str) -> Result<bool> {
        match run(
            self.0.path(),
            &["merge-base", "--is-ancestor", ancestor, head],
            None,
        )
        .await?
        .status
        .code()
        {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(invalid("could not check batch commit ancestry")),
        }
    }

    /// Refuse when Git would send a push to `url` somewhere else: `url.*.insteadOf` and
    /// `pushInsteadOf` rewrites (a fleet host maps GitHub URLs to its forge) change the
    /// repository and the principal that receive the write, so the destination the batch
    /// verified must be the one Git uses, under the same configuration as the push.
    pub async fn check_push_destination(&self, url: &str) -> Result<()> {
        self.check_push_destination_in(url, &[]).await
    }

    async fn check_push_destination_in(&self, url: &str, env: &[(String, String)]) -> Result<()> {
        // The disposable repository records the destination as a remote; Git resolves it
        // with the very command setup the push uses (`history::push_destination`), so global,
        // system and environment rewrites apply to both alike.
        const PROBE: &str = "hgl-ai-batch-destination";
        let _ = run(self.0.path(), &["remote", "remove", PROBE], None).await?;
        let added = run(self.0.path(), &["remote", "add", PROBE, url], None).await?;
        if !added.status.success() {
            return Err(invalid("could not record the batch destination"));
        }
        let resolved = crate::train::history::push_destination(self.0.path(), PROBE, env).await?;
        if resolved != url {
            return Err(invalid(
                "Git would push the batch to another destination than the one verified; publication refused",
            ));
        }
        // The push clears the HTTP headers Git's own configuration would add, so a configured
        // `Authorization` header cannot authenticate it as another writer; refuse before any
        // write a destination that reset cannot be expressed for.
        crate::train::history::http_header_reset(url)?;
        Ok(())
    }

    pub async fn push(
        &self,
        url: &str,
        branch: &str,
        before: &str,
        tip: &str,
        token: Option<&str>,
    ) -> Result<()> {
        self.push_in(url, branch, before, tip, token, &[]).await
    }

    async fn push_in(
        &self,
        url: &str,
        branch: &str,
        before: &str,
        tip: &str,
        token: Option<&str>,
        env: &[(String, String)],
    ) -> Result<()> {
        self.check_push_destination_in(url, env).await?;
        let reset = crate::train::history::http_header_reset(url)?;
        crate::train::history::push_with_lease_in(
            self.0.path(),
            url,
            branch,
            before,
            tip,
            token,
            reset.as_deref(),
            env,
        )
        .await
        .map_err(|failure| invalid(failure.reason()))
    }
}

fn invalid_stat() -> crate::Error {
    invalid("could not read a batch change record")
}

fn sha(bytes: &[u8]) -> Result<String> {
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("invalid Git object ID"))?;
    let sha = text.trim_end();
    hgl_ai_proto::check_head(sha).map_err(|_| invalid("expected one Git object ID"))?;
    Ok(sha.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg(format!("--git-dir={}", dir.display()))
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn bare() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let ok = std::process::Command::new("git")
            .args(["init", "-q", "--bare", "--template="])
            .arg(dir.path())
            .status()
            .unwrap();
        assert!(ok.success());
        dir
    }

    /// Global Git configuration with `lines`, as the batch's environment would carry it.
    fn global(dir: &std::path::Path, name: &str, lines: &str) -> Vec<(String, String)> {
        let file = dir.join(format!("{name}.gitconfig"));
        std::fs::write(&file, lines).unwrap();
        vec![
            ("GIT_CONFIG_GLOBAL".into(), file.display().to_string()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ]
    }

    /// r6 6183 (5984 item 2): a rewrite in the *global* configuration, as on a fleet host,
    /// is seen by the destination check exactly as by the push. The push does land at the
    /// rewritten destination, and the check refuses that destination before any write.
    #[tokio::test]
    async fn a_global_rewrite_is_refused_where_the_push_would_follow_it() {
        let url = "https://github.com/owner/demo.git";
        let scratch = tempfile::tempdir().unwrap();
        let elsewhere = bare();
        let batch = Git(bare());

        let plain = global(scratch.path(), "plain", "");
        batch.check_push_destination_in(url, &plain).await.unwrap();

        let rewrite = format!(
            "[url \"{}\"]\n\tpushInsteadOf = https://github.com/owner/demo.git\n",
            elsewhere.path().display()
        );
        for (key, env) in [
            (
                "pushInsteadOf",
                global(scratch.path(), "push-rewrite", &rewrite),
            ),
            (
                "insteadOf",
                global(
                    scratch.path(),
                    "fetch-rewrite",
                    &rewrite.replace("pushInsteadOf", "insteadOf"),
                ),
            ),
        ] {
            assert!(
                batch.check_push_destination_in(url, &env).await.is_err(),
                "{key}"
            );
        }

        // The same configuration sends a real push elsewhere: the check and the push agree.
        let tree = git(batch.0.path(), &["mktree"]);
        let commit = git(batch.0.path(), &["commit-tree", &tree, "-m", "c"]);
        let env = global(scratch.path(), "push-rewrite", &rewrite);
        crate::train::history::push_with_lease_in(
            batch.0.path(),
            url,
            "probe",
            "",
            &commit,
            None,
            None,
            &env,
        )
        .await
        .unwrap();
        assert_eq!(
            git(elsewhere.path(), &["rev-parse", "refs/heads/probe"]),
            commit
        );
    }

    /// Every request the scripted HTTP remote on `listener` receives while `push` runs: it
    /// records the request head and answers 404, which ends the push.
    async fn requests_during<F: std::future::Future>(
        listener: std::sync::Arc<tokio::net::TcpListener>,
        push: F,
    ) -> Vec<String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = seen.clone();
        let remote = tokio::spawn(async move {
            loop {
                let (mut conn, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                record
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&head).to_ascii_lowercase());
                let _ = conn
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        push.await;
        remote.abort();
        let seen = seen.lock().unwrap().clone();
        assert!(!seen.is_empty(), "the push reached the remote");
        seen
    }

    /// r6 6200 / 6227: Git sends every `http.extraHeader` that applies to the destination,
    /// from every configuration level, so an inherited `Authorization` header would
    /// authenticate the batch push as whoever it names. The batch push clears them all:
    /// several headers at once (plain, scoped to the URL, scoped to a path prefix, and from
    /// the environment), and headers set after Git's own empty-value reset.
    #[tokio::test]
    async fn the_batch_push_sends_no_configured_http_header() {
        let scratch = tempfile::tempdir().unwrap();
        let batch = Git(bare());
        let tree = git(batch.0.path(), &["mktree"]);
        let commit = git(batch.0.path(), &["commit-tree", &tree, "-m", "c"]);
        for (name, expected) in [
            (
                "multiple",
                &[
                    "basic plain",
                    "x-trace: 1",
                    "basic scoped",
                    "basic prefix",
                    "basic env",
                ][..],
            ),
            ("after-reset", &["basic after"][..]),
        ] {
            let listener =
                std::sync::Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
            let base = format!("http://{}", listener.local_addr().unwrap());
            let url = format!("{base}/owner/demo.git");
            let lines = match name {
                "multiple" => format!(
                    "[http]\n\textraHeader = Authorization: Basic plain\n\textraHeader = X-Trace: 1\n\
                     [http \"{base}/owner\"]\n\textraHeader = Authorization: Basic prefix\n\
                     [http \"{url}\"]\n\textraHeader = Authorization: Basic scoped\n"
                ),
                _ => "[http]\n\textraHeader = Authorization: Basic before\n\textraHeader =\n\
                      \textraHeader = Authorization: Basic after\n"
                    .into(),
            };
            let mut env = global(scratch.path(), name, &lines);
            env.extend([
                ("NO_PROXY".into(), "*".into()),
                ("no_proxy".into(), "*".into()),
            ]);
            if name == "multiple" {
                env.extend([
                    ("GIT_CONFIG_COUNT".into(), "1".into()),
                    ("GIT_CONFIG_KEY_0".into(), format!("http.{url}.extraHeader")),
                    (
                        "GIT_CONFIG_VALUE_0".into(),
                        "Authorization: Basic env".into(),
                    ),
                ]);
            }

            // Without the reset, Git sends each configured header the fixture names, and
            // honours its own empty-value reset.
            let inherited = requests_during(listener.clone(), async {
                let _ = crate::train::history::push_with_lease_in(
                    batch.0.path(),
                    &url,
                    "probe",
                    "",
                    &commit,
                    None,
                    None,
                    &env,
                )
                .await;
            })
            .await;
            let first = &inherited[0];
            for header in expected {
                assert!(first.contains(header), "{name}: {header} in {first}");
            }
            assert!(!first.contains("basic before"), "{name}");

            // The batch push sends none of them.
            let isolated = requests_during(listener, async {
                assert!(
                    batch
                        .push_in(&url, "probe", "", &commit, None, &env)
                        .await
                        .is_err()
                );
            })
            .await;
            for request in isolated {
                for header in ["authorization", "x-trace"] {
                    assert!(!request.contains(header), "{name}: {request}");
                }
            }
        }
    }

    /// A destination the header reset cannot be expressed for is refused before any write.
    #[tokio::test]
    async fn a_destination_without_a_header_reset_refuses_publication() {
        let batch = Git(bare());
        assert!(
            batch
                .check_push_destination_in("https://github.com/owner/demo.git", &[])
                .await
                .is_ok()
        );
        assert!(
            batch
                .check_push_destination_in("https://github.com/owner/demo.git?a=b", &[])
                .await
                .is_err()
        );
    }
}
