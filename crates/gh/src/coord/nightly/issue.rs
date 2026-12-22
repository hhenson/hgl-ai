//! A red nightly of the farm's repository opens one issue, or adds a comment to the one that is
//! still open (hgl-ai#3362). It names each failed test, with its unit where v3's gate ran it.
//! The number is kept on the hub, so a closed issue is left alone and the next red nightly
//! opens a new one.

use std::collections::BTreeSet;

use chrono::DateTime;
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{StepStatus, Summary};

use crate::exec::{GhCli, GhLaunch};
use crate::forge::{self, Fence, Forge as _, ForgeWrite as _, NewIssue};
use crate::guard::Guard;
use crate::{Result, Settings, invalid};

/// Of one name or line of a log. The summary bounds how many there are.
const NAME_CHARS: usize = 200;

fn key(repo: &str) -> String {
    format!("nightly.issue.{repo}")
}

/// Text from a build log in a code span: one bounded line that cannot end the span.
fn code(text: &str) -> String {
    let line: String = text
        .chars()
        .map(|c| match c {
            '`' => '\'',
            c if c.is_control() => ' ',
            c => c,
        })
        .take(NAME_CHARS)
        .collect();
    format!("`{}`", line.trim())
}

/// What failed: v3's gate states `<unit>: test <name>`; a step with a test parser gives names.
fn failures(run: &Summary) -> BTreeSet<String> {
    let tests = run.tests.failures.iter();
    let gate = run.errors.iter().filter(|e| e.step.starts_with("v3-"));
    tests
        .map(|t| format!("{}: {}", code(&t.step), code(&t.name)))
        .chain(gate.map(|e| format!("{}: {}", code(&e.step), code(&e.message))))
        .collect()
}

pub(super) fn text(run: &Summary) -> String {
    let mut out = format!(
        "Nightly build `{}` on {} failed at `{}`.\n\n",
        run.id,
        run.platform,
        run.head.as_deref().unwrap_or("unknown"),
    );
    for step in run.steps.iter().filter(|s| s.status == StepStatus::Fail) {
        let limit = step.limit.as_deref();
        let limit = limit.map_or(String::new(), |l| format!(" ({l} limit)"));
        out += &format!("- step {}{limit}\n", code(&step.name));
    }
    let failed = failures(run);
    if !failed.is_empty() {
        out += "\nFailed:\n";
    }
    for line in &failed {
        out += &format!("- {line}\n");
    }
    // The hub's copy of a summary keeps the first ones only.
    let errors = run.errors_total.saturating_sub(run.errors.len() as u64);
    let tests = run
        .tests
        .failed
        .saturating_sub(run.tests.failures.len() as u64);
    if errors + tests > 0 {
        out += &format!("- and {} more in the logs\n", errors + tests);
    }
    out + "\nThe step logs have the rest: `hgl-ai build status` with the build's id.\n"
}

/// State the failed nightly `run` on the open issue, or open one. A second call for one build
/// writes nothing: its id is in the text, and in the key of an issue it opened.
pub(super) async fn report(bus: &Bus, s: &Settings, run: &Summary, due: i64) -> Result<()> {
    let repo = run.repo.as_str();
    let (known, revision) = match bus.build_get(&key(repo)).await? {
        Some(entry) => (
            serde_json::from_slice::<u64>(&entry.value)
                .map_err(|_| invalid("invalid nightly issue"))?,
            entry.revision,
        ),
        None => (0, 0),
    };
    let gh = GhCli::for_repo(s, repo, GhLaunch::Unattended)?;
    let provider = forge::for_repo(&gh, s, repo)?;
    let guard = Guard::new(Some(bus), None);
    let forge = forge::Guarded::new(&provider, guard);
    let open = match known {
        0 => None,
        n => forge.issue(repo, n).await?.filter(|i| i.state == "open"),
    };
    if let Some(open) = open {
        let stated = |body: &str| body.contains(&run.id);
        let comments = forge.issue_comments(repo, known).await?;
        if open.body.as_deref().is_some_and(stated) || comments.iter().any(|c| stated(&c.body)) {
            return Ok(());
        }
        return forge.post_comment(repo, known, &text(run)).await;
    }
    let first_attempt =
        DateTime::from_timestamp(due, 0).ok_or_else(|| invalid("invalid nightly slot"))?;
    let made = forge
        .create_issue(
            repo,
            &NewIssue {
                key: format!("nightly-red/{}", run.id),
                first_attempt,
                title: "Nightly red: tests fail on main".into(),
                body: text(run),
                labels: Vec::new(),
            },
            &Fence::new(guard),
        )
        .await?;
    let bytes = serde_json::to_vec(&made.number).expect("a number encodes");
    bus.build_update_revision(&key(repo), &bytes, revision)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::build::StepSummary;
    use serde_json::json;

    #[test]
    fn log_text_stays_in_its_code_span_and_what_the_summary_dropped_is_counted() {
        let mut run: Summary = serde_json::from_value(json!({
            "v": 1, "id": "b1", "repo": "hgl-ai", "host": "linux", "platform": "linux",
            "executor": "local", "status": "fail", "started_at": "20261222T000000Z",
            "log_dir": "", "steps": [],
        }))
        .unwrap();
        let mut step = StepSummary::new("v3-integration", StepStatus::Fail);
        step.limit = Some("time".into());
        run.steps = vec![StepSummary::new("fmt", StepStatus::Pass), step];
        run.errors = (0..3)
            .map(|i| json!({"step":"v3-integration","message":format!("units/cap: test t{i:02}"),"start":0,"end":1}))
            .map(|v| serde_json::from_value(v).unwrap())
            .collect();
        run.errors_total = 8;
        run.errors[0].message = format!("a`b\n@someone {}", "x".repeat(NAME_CHARS));
        // An error line of another step may be any text of its log.
        run.errors[1].step = "test".into();
        let text = text(&run);
        assert!(
            text.contains("- step `v3-integration` (time limit)\n"),
            "{text}"
        );
        assert!(!text.contains("`fmt`") && !text.contains("t01"), "{text}");
        assert!(
            text.contains("- `v3-integration`: `a'b @someone xxx"),
            "{text}"
        );
        assert!(text.contains("- and 5 more in the logs\n"), "{text}");
        assert!(text.lines().all(|l| l.chars().count() < NAME_CHARS + 40));
    }
}
