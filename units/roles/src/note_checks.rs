//! The role makes Ready on the tester's pass, never on the agent's say-so.
use crate::{
    TaskFile, Trees,
    job::{Job, build_id, id},
};

fn refusal(message: impl std::fmt::Display) -> String {
    crate::redact::single_line(&message.to_string(), 1024)
}

impl Trees {
    pub async fn check_ready(&self, task: &TaskFile, head: &str) -> Result<(), String> {
        require_pushed(task.branch.as_deref(), head, |args| async move {
            self.git.remote(&self.checkout, args).await.map_err(refusal)
        })
        .await?;
        if self.head().map_err(refusal)? != head {
            return Err("HEAD changed during Ready check".into());
        }
        Ok(())
    }
}

pub fn passing_head(job: &Job) -> anyhow::Result<&str> {
    let n = job.pass().unwrap();
    let about = &n["env"]["about"];
    let b = &n["body"];
    let head = b["head"].as_str().unwrap_or_default();
    anyhow::ensure!(
        crate::check_head(head).is_ok()
            && about["head"] == head
            && n["env"]["v"] == 1
            && b["v"] == 1
            && b["steps"].as_array().is_some_and(|steps| steps
                .iter()
                .all(|s| matches!(s["status"].as_str(), Some("pass" | "skipped"))))
            && b["tests"]["skipped"].is_u64()
            && b["tests"]["failed"] == 0
            && b["tests"]["passed"].is_u64()
            && b["build"].as_str().is_some_and(build_id)
            && b["id"].as_str().is_some_and(build_id)
            && about["ask"].as_str().is_some_and(id),
        "invalid release test proof"
    );
    {
        let h = job
            .handoff
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing Ready build request"))?;
        let role = &h["record"]["role"];
        anyhow::ensure!(
            role["head"] == head
                && role["owed"] != true
                // Only the bridge knows the envelope id it assigns. A role
                // can correlate its own build via req.builder.run.body.id.
                && role["asked"].as_array().is_some_and(|ids| {
                    if ids.iter().any(|i| i.as_str().is_some_and(build_id)) {
                        ids.contains(&b["build"])
                    } else {
                        ids.contains(&about["ask"])
                    }
                }),
            "test is not for this request and head"
        );
    }
    Ok(head)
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
    let pushed = listed.lines().find_map(|line| {
        let (sha, name) = line.split_once('\t')?;
        (name == refname && crate::check_head(sha).is_ok()).then(|| sha.to_string())
    });
    match pushed {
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
