//! FORGE-9: judge a release candidate's required hosted jobs (#836).
//!
//! A result counts only when it comes from the configured workflow file, in a run started by
//! the push to this attempt's candidate branch, at `R`. Providers report the runs they see at
//! `R`; this module decides, so the rule is the same for every provider.

use std::time::Duration;

use hgl_ai_config::ReleaseCheck;
use serde::{Deserialize, Serialize};

/// FORGE-9: a required job with no counted run this long after the push ends the attempt.
pub const ABSENT_AFTER: Duration = Duration::from_secs(30 * 60);

/// One job of a hosted workflow run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobResult {
    pub name: String,
    /// `queued`, `in_progress`, `completed`, ...
    pub status: String,
    /// Set once `status` is `completed`: `success`, `failure`, `skipped`, `cancelled`, ...
    pub conclusion: Option<String>,
}

/// One hosted workflow run seen at the candidate's commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRun {
    pub id: u64,
    /// Path of the workflow file, for example `.github/workflows/ci.yml`.
    pub workflow_path: String,
    /// The event that started the run (`push`, `workflow_dispatch`, ...).
    pub event: String,
    /// The branch the run was started for.
    pub head_branch: String,
    pub head_sha: String,
    pub jobs: Vec<JobResult>,
}

/// The verdict on an attempt's candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckVerdict {
    /// Every required job passed in a counted run.
    Passed,
    /// Some required job has not finished, or has no counted run yet within [`ABSENT_AFTER`].
    Pending(Vec<String>),
    /// A required job failed, was skipped, or had no counted run after [`ABSENT_AFTER`].
    Failed(Vec<String>),
}

/// The candidate branch for an attempt (FORGE-9): a new branch per attempt, never reused.
pub fn candidate_branch(attempt_id: &str) -> String {
    format!("release/candidate-{attempt_id}")
}

/// Whether `path` names the configured workflow file. The configuration may name the file
/// alone (`ci.yml`) or its path in the repository (`.github/workflows/ci.yml`).
fn same_workflow(configured: &str, path: &str) -> bool {
    let configured = configured.trim().trim_start_matches("./");
    if configured.contains('/') {
        return path == configured;
    }
    path.rsplit('/').next() == Some(configured)
}

/// Judge `checks` against the `runs` seen at `release_commit` (FORGE-9).
///
/// `since_push` is the time since the candidate branch was first seen at `R`.
pub fn judge(
    checks: &[ReleaseCheck],
    runs: &[WorkflowRun],
    branch: &str,
    release_commit: &str,
    since_push: Duration,
) -> CheckVerdict {
    if checks.is_empty() {
        return CheckVerdict::Failed(vec!["no required checks are configured".into()]);
    }
    let mut pending = Vec::new();
    let mut failed = Vec::new();
    for check in checks {
        let label = format!("{}:{}", check.workflow, check.job);
        // The newest counted run of this workflow decides (a re-run supersedes the first).
        let counted = runs
            .iter()
            .filter(|r| {
                r.event == "push"
                    && r.head_branch == branch
                    && r.head_sha == release_commit
                    && same_workflow(&check.workflow, &r.workflow_path)
            })
            .max_by_key(|r| r.id);
        let named: Vec<&JobResult> = counted
            .map(|r| r.jobs.iter().filter(|j| j.name == check.job).collect())
            .unwrap_or_default();
        if named.len() > 1 {
            // Two jobs answer to one name: which one is required is ambiguous, so refuse.
            failed.push(format!(
                "{label} ambiguous ({} jobs of that name)",
                named.len()
            ));
            continue;
        }
        match named.first().copied() {
            None if since_push >= ABSENT_AFTER => failed.push(format!("{label} absent")),
            None => pending.push(format!("{label} not yet run")),
            Some(j) if j.status != "completed" => pending.push(format!("{label} {}", j.status)),
            Some(j) => match j.conclusion.as_deref() {
                Some("success") => {}
                Some(other) => failed.push(format!("{label} {other}")),
                None => failed.push(format!("{label} completed without a conclusion")),
            },
        }
    }
    if !failed.is_empty() {
        CheckVerdict::Failed(failed)
    } else if !pending.is_empty() {
        CheckVerdict::Pending(pending)
    } else {
        CheckVerdict::Passed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: &str = "1111111111111111111111111111111111111111";
    const OTHER: &str = "2222222222222222222222222222222222222222";

    fn check(workflow: &str, job: &str) -> ReleaseCheck {
        ReleaseCheck {
            workflow: workflow.into(),
            job: job.into(),
        }
    }

    fn run(
        id: u64,
        path: &str,
        event: &str,
        branch: &str,
        sha: &str,
        jobs: &[(&str, &str, Option<&str>)],
    ) -> WorkflowRun {
        WorkflowRun {
            id,
            workflow_path: path.into(),
            event: event.into(),
            head_branch: branch.into(),
            head_sha: sha.into(),
            jobs: jobs
                .iter()
                .map(|(n, s, c)| JobResult {
                    name: (*n).into(),
                    status: (*s).into(),
                    conclusion: c.map(str::to_string),
                })
                .collect(),
        }
    }

    #[test]
    fn only_the_candidate_push_run_of_the_named_workflow_counts() {
        let branch = candidate_branch("a1");
        let checks = [check("ci.yml", "test")];
        let early = Duration::from_secs(60);
        let late = ABSENT_AFTER;

        // Green at R, but from another ref: not counted.
        let other_ref = [run(
            1,
            ".github/workflows/ci.yml",
            "push",
            "main",
            R,
            &[("test", "completed", Some("success"))],
        )];
        assert!(matches!(
            judge(&checks, &other_ref, &branch, R, early),
            CheckVerdict::Pending(_)
        ));
        assert!(matches!(
            judge(&checks, &other_ref, &branch, R, late),
            CheckVerdict::Failed(_)
        ));

        // A same-named job of another workflow: not counted.
        let other_wf = [run(
            2,
            ".github/workflows/lint.yml",
            "push",
            &branch,
            R,
            &[("test", "completed", Some("success"))],
        )];
        assert!(matches!(
            judge(&checks, &other_wf, &branch, R, late),
            CheckVerdict::Failed(_)
        ));

        // A manual start on the branch, or a run at another commit: not counted.
        let manual = [run(
            3,
            ".github/workflows/ci.yml",
            "workflow_dispatch",
            &branch,
            R,
            &[("test", "completed", Some("success"))],
        )];
        assert!(matches!(
            judge(&checks, &manual, &branch, R, late),
            CheckVerdict::Failed(_)
        ));
        let other_sha = [run(
            4,
            ".github/workflows/ci.yml",
            "push",
            &branch,
            OTHER,
            &[("test", "completed", Some("success"))],
        )];
        assert!(matches!(
            judge(&checks, &other_sha, &branch, R, late),
            CheckVerdict::Failed(_)
        ));

        // The counted run passes.
        let good = [run(
            5,
            ".github/workflows/ci.yml",
            "push",
            &branch,
            R,
            &[("test", "completed", Some("success"))],
        )];
        assert_eq!(
            judge(&checks, &good, &branch, R, early),
            CheckVerdict::Passed
        );
        let by_path = [check(".github/workflows/ci.yml", "test")];
        assert_eq!(
            judge(&by_path, &good, &branch, R, early),
            CheckVerdict::Passed
        );
    }

    #[test]
    fn failed_skipped_absent_and_running_jobs() {
        let branch = candidate_branch("a2");
        let checks = [check("ci.yml", "test"), check("ci.yml", "build")];
        let t = Duration::from_secs(10);
        let failed = [run(
            1,
            ".github/workflows/ci.yml",
            "push",
            &branch,
            R,
            &[
                ("test", "completed", Some("failure")),
                ("build", "completed", Some("success")),
            ],
        )];
        assert!(
            matches!(judge(&checks, &failed, &branch, R, t), CheckVerdict::Failed(v) if v == ["ci.yml:test failure"])
        );
        let skipped = [run(
            1,
            ".github/workflows/ci.yml",
            "push",
            &branch,
            R,
            &[
                ("test", "completed", Some("skipped")),
                ("build", "completed", Some("success")),
            ],
        )];
        assert!(
            matches!(judge(&checks, &skipped, &branch, R, t), CheckVerdict::Failed(v) if v == ["ci.yml:test skipped"])
        );
        let running = [run(
            1,
            ".github/workflows/ci.yml",
            "push",
            &branch,
            R,
            &[
                ("test", "in_progress", None),
                ("build", "completed", Some("success")),
            ],
        )];
        assert!(matches!(
            judge(&checks, &running, &branch, R, ABSENT_AFTER),
            CheckVerdict::Pending(_)
        ));
        let missing_job = [run(
            1,
            ".github/workflows/ci.yml",
            "push",
            &branch,
            R,
            &[("build", "completed", Some("success"))],
        )];
        assert!(matches!(
            judge(&checks, &missing_job, &branch, R, t),
            CheckVerdict::Pending(_)
        ));
        assert!(
            matches!(judge(&checks, &missing_job, &branch, R, ABSENT_AFTER), CheckVerdict::Failed(v) if v == ["ci.yml:test absent"])
        );
        // A re-run of the same workflow supersedes the first run.
        let rerun = [
            run(
                1,
                ".github/workflows/ci.yml",
                "push",
                &branch,
                R,
                &[
                    ("test", "completed", Some("failure")),
                    ("build", "completed", Some("success")),
                ],
            ),
            run(
                2,
                ".github/workflows/ci.yml",
                "push",
                &branch,
                R,
                &[
                    ("test", "completed", Some("success")),
                    ("build", "completed", Some("success")),
                ],
            ),
        ];
        assert_eq!(judge(&checks, &rerun, &branch, R, t), CheckVerdict::Passed);
    }

    #[test]
    fn ambiguous_job_names_and_no_requirements_never_pass() {
        let branch = candidate_branch("a3");
        let checks = [check("ci.yml", "test")];
        let t = Duration::from_secs(10);
        let twins = [run(
            1,
            ".github/workflows/ci.yml",
            "push",
            &branch,
            R,
            &[
                ("test", "completed", Some("success")),
                ("test", "completed", Some("skipped")),
            ],
        )];
        assert!(
            matches!(judge(&checks, &twins, &branch, R, t), CheckVerdict::Failed(v) if v[0].contains("ambiguous"))
        );
        let good = [run(
            1,
            ".github/workflows/ci.yml",
            "push",
            &branch,
            R,
            &[("test", "completed", Some("success"))],
        )];
        assert!(matches!(
            judge(&[], &good, &branch, R, t),
            CheckVerdict::Failed(_)
        ));
    }
}
