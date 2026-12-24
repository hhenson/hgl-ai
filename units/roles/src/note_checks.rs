//! The role makes Ready on the tester's pass, never on the agent's say-so.
use crate::{TaskFile, Trees, job::Job, work::read_work};
use serde_json::Value;
use std::path::Path;

fn refusal(message: impl std::fmt::Display) -> String {
    crate::redact::single_line(&message.to_string(), 1024)
}

impl Trees {
    pub async fn check_ready(&self, dir: &Path, task: &TaskFile, head: &str) -> Result<(), String> {
        // A submodule that waits for its merged pin is no change of the task's.
        let behind = read_work(dir).map_err(refusal)?.behind;
        let but = self
            .but_unedited(&self.checkout, &behind)
            .map_err(refusal)?;
        self.check_pushed(task, head, &but).await
    }

    /// [`Self::check_ready`] for a pin updater. Its commit moves a pin and leaves the
    /// submodule's directory where it was, so what one holds is no change here.
    pub async fn check_pins(&self, task: &TaskFile, head: &str) -> Result<(), String> {
        let but = ["--ignore-submodules=all".to_owned()];
        self.check_pushed(task, head, &but).await
    }

    /// `but` is what `git status` passes over.
    async fn check_pushed(
        &self,
        task: &TaskFile,
        head: &str,
        but: &[String],
    ) -> Result<(), String> {
        require_pushed(task.branch.as_deref(), head, |mut args| {
            if args[0] == "status" {
                args.extend(but.iter().cloned());
            }
            async move { self.git.remote(&self.checkout, args).await.map_err(refusal) }
        })
        .await?;
        if self.head().map_err(refusal)? != head {
            return Err("HEAD changed during Ready check".into());
        }
        Ok(())
    }

    /// [`Self::check_ready`] at the head that an override names, which the task's pull
    /// request `pr` has too, where one is known.
    pub async fn check_override(
        &self,
        dir: &Path,
        task: &TaskFile,
        head: &str,
        pr: Option<u64>,
    ) -> Result<(), String> {
        let here = self.head().map_err(refusal)?;
        if here != head {
            return Err(refusal(format!(
                "Ready refused: the task tree is at {here}, and the override names {head}"
            )));
        }
        self.check_ready(dir, task, head).await?;
        let Some(pr) = pr else {
            return Ok(());
        };
        let refname = format!("refs/pull/{pr}/head");
        let args = ["ls-remote", "origin", &refname];
        let listed = self.git.remote(&self.checkout, args).await.map_err(|e| {
            refusal(format!(
                "Ready refused: cannot read the head of pull request {pr}: {e}"
            ))
        })?;
        match listed_head(&listed, &refname) {
            Some(at) if at == head => Ok(()),
            Some(at) => Err(refusal(format!(
                "Ready refused: pull request {pr} is at {at}, and the override names {head}"
            ))),
            None => Err(refusal(format!(
                "Ready refused: the forge has no head of pull request {pr}"
            ))),
        }
    }
}

/// The commit of `refname` in what `git ls-remote` printed.
fn listed_head(listed: &str, refname: &str) -> Option<String> {
    listed.lines().find_map(|line| {
        let (sha, name) = line.split_once('\t')?;
        (name == refname && crate::check_head(sha).is_ok()).then(|| sha.to_string())
    })
}

/// Why the matched pass makes no Ready at `head`, which is checked out and pushed.
pub fn check_pass(job: &Job, pass: &Value, head: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        pass["body"]["head"] == head && pass["env"]["about"]["head"] == head,
        "test for a different head"
    );
    let handoff = job.handoff.as_ref();
    let role = handoff.map(|h| &h["record"]["role"]);
    anyhow::ensure!(
        role.is_some_and(|r| r["head"] == head && r["owed"] != true),
        "the last round end is not at the tested head"
    );
    Ok(())
}

async fn require_pushed<F: Future<Output = Result<String, String>> + Send>(
    branch: Option<&str>,
    head: &str,
    git: impl Fn(Vec<String>) -> F,
) -> Result<(), String> {
    let status = git(vec![
        "status".into(),
        "--porcelain".into(),
        "--untracked-files=all".into(),
    ])
    .await
    .map_err(|e| refusal(format!("Ready refused: cannot read the task tree: {e}")))?;
    let changed = status.lines().filter(|line| !line.is_empty()).count();
    if changed > 0 {
        return Err(refusal(format!(
            "Ready refused: the task tree has {changed} uncommitted change(s); commit and \
                 push them first"
        )));
    }
    let Some(branch) = branch.filter(|branch| !branch.is_empty()) else {
        return Err(refusal(format!(
            "Ready refused: the task's branch is unknown, so tree HEAD {head} cannot be \
                 checked against origin"
        )));
    };
    let refname = format!("refs/heads/{branch}");
    let listed = git(vec!["ls-remote".into(), "origin".into(), refname.clone()])
        .await
        .map_err(|e| {
            refusal(format!(
                "Ready refused: cannot read the pushed head of {branch}: {e}"
            ))
        })?;
    match listed_head(&listed, &refname) {
        Some(pushed) if pushed == head => Ok(()),
        Some(pushed) => Err(refusal(format!(
            "Ready refused: tree HEAD {head} is not the pushed head {pushed} of {branch}; \
                 push it first"
        ))),
        None => Err(refusal(format!(
            "Ready refused: branch {branch} has no pushed head (tree HEAD {head}); push it \
                 first"
        ))),
    }
}

#[cfg(test)]
#[tokio::test]
async fn ready_requires_a_clean_tree_and_its_exact_pushed_branch() {
    let head = "a".repeat(40);
    let other = "b".repeat(40);
    for (dirty, remote, allowed) in [
        (false, format!("{head}\trefs/heads/topic"), true),
        (false, format!("{head}\trefs/heads/other"), false),
        (false, format!("{other}\trefs/heads/topic"), false),
        (false, String::new(), false),
        (true, String::new(), false),
    ] {
        let remote = &remote;
        let result = require_pushed(Some("topic"), &head, |args| async move {
            if args == ["status", "--porcelain", "--untracked-files=all"] {
                return Ok(if dirty {
                    " M file".into()
                } else {
                    String::new()
                });
            }
            assert!(!dirty);
            assert_eq!(args, ["ls-remote", "origin", "refs/heads/topic"]);
            Ok(remote.clone())
        })
        .await;
        assert_eq!(result.is_ok(), allowed);
    }
}
