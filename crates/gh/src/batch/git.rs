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
        // The disposable repository records the destination as a remote; Git then resolves
        // it with every rewrite in its configuration, as the push would.
        const PROBE: &str = "hgl-ai-batch-destination";
        let _ = run(self.0.path(), &["remote", "remove", PROBE], None).await?;
        let added = run(self.0.path(), &["remote", "add", PROBE, url], None).await?;
        if !added.status.success() {
            return Err(invalid("could not record the batch destination"));
        }
        let out = run(self.0.path(), &["remote", "get-url", "--push", PROBE], None).await?;
        let resolved = std::str::from_utf8(&out.stdout).map(str::trim);
        if !out.status.success() || resolved != Ok(url) {
            return Err(invalid(
                "Git would push the batch to another destination than the one verified; publication refused",
            ));
        }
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
        self.check_push_destination(url).await?;
        crate::train::history::push_with_lease(self.0.path(), url, branch, before, tip, token).await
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

    async fn bare(config: &[(&str, &str)]) -> Git {
        let dir = tempfile::tempdir().unwrap();
        let ok = std::process::Command::new("git")
            .args(["init", "-q", "--bare", "--template="])
            .arg(dir.path())
            .status()
            .unwrap();
        assert!(ok.success());
        for (key, value) in config {
            let ok = std::process::Command::new("git")
                .arg(format!("--git-dir={}", dir.path().display()))
                .args(["config", key, value])
                .status()
                .unwrap();
            assert!(ok.success());
        }
        Git(dir)
    }

    /// r6 6171 (5984 item 2): the batch publishes only where Git really pushes the
    /// verified URL; a URL rewrite in Git's configuration refuses publication.
    #[tokio::test]
    async fn a_rewritten_push_destination_refuses_publication() {
        let url = "https://github.com/owner/demo.git";
        bare(&[]).await.check_push_destination(url).await.unwrap();
        for key in [
            "url.https://forge.example.test/mirror/.insteadOf",
            "url.https://forge.example.test/mirror/.pushInsteadOf",
        ] {
            let git = bare(&[(key, "https://github.com/")]).await;
            assert!(git.check_push_destination(url).await.is_err(), "{key}");
        }
    }
}
